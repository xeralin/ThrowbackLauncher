use std::fmt::Display;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;

pub use network::{Applicant, CODE_LIMIT, Hosted, Key, Link, NETWORKS, Network, Player, View};
use network::{Client, Config, Fault, Refusal};

pub use self::device::unprompted;
use crate::env::Paths;
use crate::log;
use crate::settings::DEFAULT_USERNAME;

#[derive(Debug, PartialEq)]
pub enum Update {
    View(View),
    Failed(String),
    Unattached(String),
    Detached(String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Request {
    Cancel,
    Leave(Key),
    Remove(Key, Key),
    Rename(String),
    Decide(Key, Key, bool),
    Renew(Key),
    Lock(Key, bool),
    Create,
    Delete(Key),
    Switch(Key, bool),
}

pub trait Session: Send + Sync {
    fn enter(&self, code: &str) -> Result<(), String>;
    fn request(&self, request: Request);
    fn attach(self: Arc<Self>);
}

pub type Notify = Arc<dyn Fn(Update) + Send + Sync>;

pub type Startup = Box<dyn FnOnce() -> Result<Arc<dyn Session>, String> + Send>;

struct Line {
    client: Client,
    notify: Notify,
    hold: Mutex<Option<device::Hold>>,
    abort: Arc<device::Abort>,
}

impl Drop for Line {
    fn drop(&mut self) {
        self.abort.cancel();
    }
}

static REMAINS: AtomicUsize = AtomicUsize::new(0);

struct Remains;

impl Remains {
    fn new() -> Self {
        REMAINS.fetch_add(1, Ordering::AcqRel);
        Self
    }
}

impl Drop for Remains {
    fn drop(&mut self) {
        REMAINS.fetch_sub(1, Ordering::AcqRel);
    }
}

struct Relay {
    notify: Notify,
    _remains: Remains,
}

impl Relay {
    fn pass(&self, update: network::Update) {
        (self.notify)(translate(update));
    }
}

pub fn settled() -> bool {
    REMAINS.load(Ordering::Acquire) == 0
}

pub fn shown(name: &str) -> String {
    let name = network::clip(name);
    match name.is_empty() {
        true => DEFAULT_USERNAME.to_owned(),
        false => name,
    }
}

pub(crate) const SETUP_FAILED: &str = "Multiplayer setup failed";

fn setup_failed(detail: &dyn Display) -> String {
    log::fail(SETUP_FAILED, detail)
}

fn failure(abort: &device::Abort, detail: String) -> String {
    match abort.cancelled() {
        true => detail,
        false => setup_failed(&detail),
    }
}

pub fn start(paths: &Paths, name: &str, notify: Notify) -> Startup {
    let config = Config {
        book: paths.multiplayer_file(),
        name: shown(name),
        bootstrap: network::BOOTSTRAP.map(String::from).to_vec(),
    };
    let relay = Relay {
        notify: notify.clone(),
        _remains: Remains::new(),
    };
    Box::new(move || {
        #[cfg(windows)]
        device::check()?;
        let client = Client::start(config, move |update| relay.pass(update));
        let client = client.map_err(|error| log::fail("Multiplayer start failed", error))?;
        Ok(Arc::new(Line {
            client,
            notify,
            hold: Mutex::default(),
            abort: Arc::default(),
        }))
    })
}

pub fn stored(paths: &Paths, name: &str) -> Vec<Network> {
    network::stored(paths.multiplayer_file(), &shown(name))
}

pub fn readable(code: &str) -> Result<(), String> {
    match network::readable(code) {
        true => Ok(()),
        false => Err(rejection(Fault::Code)),
    }
}

fn translate(update: network::Update) -> Update {
    let plain = |message: &str| Update::Failed(message.to_owned());
    match update {
        network::Update::View(view) => Update::View(view),
        network::Update::Refused(Refusal::Full) => plain("Network is full"),
        network::Update::Refused(Refusal::Declined) => plain("Join request declined"),
        network::Update::Refused(Refusal::Address) => plain("Address already in use"),
        network::Update::Refused(Refusal::Locked) => plain("Network is locked"),
        network::Update::Removed => plain("Removed from the network"),
        network::Update::TimedOut => plain("Network join timed out"),
        network::Update::Detached(detail) => Update::Detached(detail),
    }
}

fn rejection(fault: Fault) -> String {
    let message = match fault {
        Fault::Code => "Code is not valid",
        Fault::Own => "Code is your own",
        Fault::Limit => "Network limit reached",
    };
    message.to_owned()
}

impl Session for Line {
    fn enter(&self, code: &str) -> Result<(), String> {
        self.client.enter(code).map_err(rejection)
    }

    fn request(&self, request: Request) {
        match request {
            Request::Cancel => self.client.cancel(),
            Request::Leave(network) => self.client.leave(&network),
            Request::Remove(network, player) => self.client.remove(&network, &player),
            Request::Rename(name) => self.client.rename(&shown(&name)),
            Request::Decide(network, applicant, accept) => {
                self.client.decide(&network, &applicant, accept);
            }
            Request::Renew(network) => self.client.renew(&network),
            Request::Lock(network, locked) => self.client.lock(&network, locked),
            Request::Create => self.client.create(),
            Request::Delete(network) => self.client.delete(&network),
            Request::Switch(network, on) => self.client.switch(&network, on),
        }
    }

    fn attach(self: Arc<Self>) {
        let (line, abort, remains) = (Arc::downgrade(&self), self.abort.clone(), Remains::new());
        let address = self.client.address();
        thread::spawn(move || {
            let _remains = remains;
            let opened = device::open(address, &abort);
            let Some(line) = line.upgrade() else {
                return;
            };
            match opened {
                Ok((adapter, hold)) => {
                    line.client.attach(adapter);
                    *line.hold.lock().unwrap_or_else(PoisonError::into_inner) = Some(hold);
                }
                Err(message) => (line.notify)(Update::Unattached(message)),
            }
        });
    }
}

#[cfg(target_os = "linux")]
mod device {
    use std::fs;
    use std::io::{BufRead, BufReader};
    use std::net::Ipv4Addr;
    use std::process::{Child, Command, Output, Stdio};
    use std::sync::{Arc, Mutex, PoisonError};
    use std::thread;

    use network::adapter::Tap;
    use network::{Adapter, DISCOVERY, PREFIX};

    use super::{Remains, failure};
    use crate::rvpn;

    const DEVICE: &str = "throwback0";
    const TAG: &str = "throwback";
    const TABLE: u32 = 186;
    const RULES: [u32; 2] = [18600, 18601];
    const GRANTS: [&str; 2] = ["settings.modify.own", "network-control"];
    const UFW: &str = "/etc/ufw/ufw.conf";
    const IGNORE_SIGNALS: &str = "trap '' PIPE INT HUP TERM";
    const READY: &str = "ready";
    const DECLINED: [i32; 2] = [126, 127];

    pub struct Hold(Option<(Child, Remains)>);

    #[derive(Default)]
    pub struct Abort(Mutex<Watch>);

    #[derive(Default)]
    struct Watch {
        cancelled: bool,
        helper: Option<u32>,
    }

    fn stop(helper: u32) {
        unsafe { libc::kill(helper as libc::pid_t, libc::SIGTERM) };
    }

    impl Abort {
        pub fn cancel(&self) {
            let mut watch = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            watch.cancelled = true;
            if let Some(helper) = watch.helper {
                stop(helper);
            }
        }

        pub fn cancelled(&self) -> bool {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .cancelled
        }

        fn follow(&self, helper: Option<u32>) {
            let mut watch = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            watch.helper = helper;
            if let Some(helper) = helper.filter(|_| watch.cancelled) {
                stop(helper);
            }
        }
    }

    impl Drop for Hold {
        fn drop(&mut self) {
            if let Some((mut helper, remains)) = self.0.take() {
                drop(helper.stdin.take());
                thread::spawn(move || {
                    let _remains = remains;
                    helper.wait()
                });
            }
        }
    }

    pub fn unprompted() -> bool {
        let mut asked = Command::new("nmcli");
        asked.args(["-t", "-f", "PERMISSION,VALUE", "general", "permissions"]);
        let answer = asked.env("LC_ALL", "C").stderr(Stdio::null()).output();
        let active = |unit: &str| {
            let mut asked = Command::new("systemctl");
            asked
                .args(["is-active", "--quiet", unit])
                .stderr(Stdio::null());
            asked.status().is_ok_and(|status| status.success())
        };
        let ufw = fs::read_to_string(UFW).unwrap_or_default();
        answer.is_ok_and(|answer| granted(&answer)) && !walled(active, &ufw)
    }

    fn granted(answer: &Output) -> bool {
        let answer = String::from_utf8_lossy(&answer.stdout);
        let held = |grant: &&str| {
            let wanted = format!("org.freedesktop.NetworkManager.{grant}:yes");
            answer.lines().any(|line| line == wanted)
        };
        GRANTS.iter().all(held)
    }

    fn walled(active: impl Fn(&str) -> bool, ufw: &str) -> bool {
        let enabled = ufw.lines().any(|line| line.trim() == "ENABLED=yes");
        !active("firewalld") && (enabled || active("nftables"))
    }

    fn mac(address: Ipv4Addr) -> String {
        let mac = network::hardware(address).map(|byte| format!("{byte:02x}"));
        mac.join(":")
    }

    fn managed(address: Ipv4Addr) -> String {
        let (mac, [first, second]) = (mac(address), RULES);
        format!(
            "{IGNORE_SIGNALS}; nmcli connection delete {DEVICE}; \
             nmcli connection add save no type tun con-name {DEVICE} ifname {DEVICE} mode tap \
             owner \"$(id -u)\" connection.permissions \"user:$(id -un)\" \
             connection.autoconnect no connection.zone trusted \
             ethernet.cloned-mac-address {mac} \
             ipv4.method manual ipv4.addresses {address}/{PREFIX} ipv4.never-default yes \
             ipv4.routes \"255.255.255.255/32 table={TABLE}\" ipv4.routing-rules \
             \"priority {first} ipproto 17 dport {DISCOVERY} table 254 suppress_prefixlength 31, \
             priority {second} ipproto 17 dport {DISCOVERY} table {TABLE}\" \
             ipv6.method disabled && nmcli --wait 10 connection up {DEVICE} && \
             echo {READY} && cat > /dev/null; nmcli connection delete {DEVICE}; exit 1"
        )
    }

    fn rooted(uid: u32, address: Ipv4Addr) -> String {
        let (mac, [first, second]) = (mac(address), RULES);
        let open = rvpn::firewall_open(DEVICE, TAG);
        let close = format!(
            "ip link delete {DEVICE}; ip rule del priority {first}; \
             ip rule del priority {second}; {}",
            rvpn::firewall_close(DEVICE, TAG)
        );
        format!(
            "{IGNORE_SIGNALS}; modprobe tun; {close}; \
             ip tuntap add dev {DEVICE} mode tap user {uid} && {{ \
             nmcli device set {DEVICE} managed no; {open}; \
             ip link set dev {DEVICE} address {mac} up && \
             ip addr add {address}/{PREFIX} dev {DEVICE} && \
             ip route add 255.255.255.255/32 dev {DEVICE} table {TABLE} && \
             ip rule add priority {first} ipproto udp dport {DISCOVERY} \
             lookup main suppress_prefixlength 31 && \
             ip rule add priority {second} ipproto udp dport {DISCOVERY} lookup {TABLE} && \
             echo {READY} && cat > /dev/null; }}; {close}; exit 1"
        )
    }

    fn summon(command: &mut Command, abort: &Abort) -> Result<Child, String> {
        let pipes = command.stdin(Stdio::piped()).stdout(Stdio::piped());
        let spawned = pipes.stderr(Stdio::null()).spawn();
        let mut helper = spawned.map_err(|error| error.to_string())?;
        abort.follow(Some(helper.id()));
        let lines = helper
            .stdout
            .take()
            .map(|output| BufReader::new(output).lines());
        let mut lines = lines.into_iter().flatten().map_while(Result::ok);
        let ready = lines.any(|line| line == READY);
        abort.follow(None);
        if ready {
            return Ok(helper);
        }
        let code = helper.wait().ok().and_then(|status| status.code());
        Err(if code.is_some_and(|code| DECLINED.contains(&code)) {
            "authorization was declined".to_owned()
        } else {
            "could not create the network device".to_owned()
        })
    }

    pub fn open(address: Ipv4Addr, abort: &Abort) -> Result<(Arc<dyn Adapter>, Hold), String> {
        let helper = if unprompted() {
            summon(
                Command::new("/bin/sh").args(["-c", &managed(address)]),
                abort,
            )
        } else {
            rvpn::preflight().map_err(|error| error.to_string())?;
            let script = rooted(unsafe { libc::getuid() }, address);
            summon(
                Command::new("pkexec").args(["/bin/sh", "-c", &script]),
                abort,
            )
        };
        let helper = helper.map_err(|detail| failure(abort, detail))?;
        let hold = Hold(Some((helper, Remains::new())));
        let device = Tap::open(DEVICE).map_err(|error| failure(abort, error.to_string()))?;
        Ok((Arc::new(device), hold))
    }

    #[cfg(test)]
    mod tests {
        use std::time::{Duration, Instant};

        use super::*;

        #[test]
        fn the_network_manager_builds_the_device_without_a_prompt_and_drops_it_at_the_end() {
            assert_eq!(
                managed(Ipv4Addr::new(10, 186, 0, 5)),
                "trap '' PIPE INT HUP TERM; nmcli connection delete throwback0; \
                 nmcli connection add save no type tun con-name throwback0 ifname throwback0 \
                 mode tap owner \"$(id -u)\" connection.permissions \"user:$(id -un)\" \
                 connection.autoconnect no connection.zone trusted \
                 ethernet.cloned-mac-address 02:54:0a:ba:00:05 \
                 ipv4.method manual ipv4.addresses 10.186.0.5/16 ipv4.never-default yes \
                 ipv4.routes \"255.255.255.255/32 table=186\" ipv4.routing-rules \
                 \"priority 18600 ipproto 17 dport 1200 table 254 suppress_prefixlength 31, \
                 priority 18601 ipproto 17 dport 1200 table 186\" \
                 ipv6.method disabled && nmcli --wait 10 connection up throwback0 && \
                 echo ready && cat > /dev/null; nmcli connection delete throwback0; exit 1"
            );
        }

        #[test]
        fn the_root_helper_builds_the_device_for_the_user_and_removes_it_at_the_end() {
            let close = format!(
                "ip link delete throwback0; ip rule del priority 18600; \
                 ip rule del priority 18601; {}",
                rvpn::firewall_close("throwback0", "throwback")
            );
            let open = rvpn::firewall_open("throwback0", "throwback");
            assert_eq!(
                rooted(1000, Ipv4Addr::new(10, 186, 0, 5)),
                format!(
                    "trap '' PIPE INT HUP TERM; modprobe tun; {close}; \
                     ip tuntap add dev throwback0 mode tap user 1000 && {{ \
                     nmcli device set throwback0 managed no; {open}; \
                     ip link set dev throwback0 address 02:54:0a:ba:00:05 up && \
                     ip addr add 10.186.0.5/16 dev throwback0 && \
                     ip route add 255.255.255.255/32 dev throwback0 table 186 && \
                     ip rule add priority 18600 ipproto udp dport 1200 \
                     lookup main suppress_prefixlength 31 && \
                     ip rule add priority 18601 ipproto udp dport 1200 lookup 186 && \
                     echo ready && cat > /dev/null; }}; {close}; exit 1"
                )
            );
            assert!(open.contains("iifname throwback0 accept comment throwback"));
            assert!(close.contains("--remove-interface=throwback0"));
        }

        #[test]
        fn the_prompt_is_skipped_only_when_both_grants_say_yes() {
            let answer = |text: &str| Output {
                status: Default::default(),
                stdout: text.as_bytes().to_vec(),
                stderr: Vec::new(),
            };
            let own = "org.freedesktop.NetworkManager.settings.modify.own";
            let control = "org.freedesktop.NetworkManager.network-control";
            assert!(granted(&answer(&format!("{own}:yes\n{control}:yes\n"))));
            assert!(!granted(&answer(&format!("{own}:auth\n{control}:yes\n"))));
            assert!(!granted(&answer(&format!("{own}:yes\n{control}:no\n"))));
            assert!(!granted(&answer(&format!("{own}:yes\n"))));
            assert!(!granted(&answer("")));
        }

        #[test]
        fn only_a_firewall_that_the_zone_cannot_open_asks_for_the_password() {
            let only = |wanted: &'static str| move |unit: &str| unit == wanted;
            assert!(!walled(only("firewalld"), "ENABLED=yes\n"));
            assert!(walled(|_| false, "# comment\nENABLED=yes\n"));
            assert!(walled(only("nftables"), ""));
            assert!(!walled(|_| false, "ENABLED=no\n"));
        }

        #[test]
        fn the_helper_counts_as_up_once_it_reports_ready_and_ends_with_its_input() {
            let script =
                format!("{IGNORE_SIGNALS}; echo noise; echo ready && cat > /dev/null; exit 1");
            let mut helper =
                summon(Command::new("sh").args(["-c", &script]), &Abort::default()).unwrap();
            let id = helper.id().to_string();
            assert!(
                Command::new("kill")
                    .args(["-TERM", &id])
                    .status()
                    .unwrap()
                    .success()
            );
            thread::sleep(std::time::Duration::from_millis(100));
            assert_eq!(helper.try_wait().unwrap(), None);
            drop(helper.stdin.take());
            assert_eq!(helper.wait().unwrap().code(), Some(1));
        }

        #[test]
        fn a_declined_prompt_and_a_failed_setup_are_told_apart() {
            let run = |script: &str| {
                summon(Command::new("sh").args(["-c", script]), &Abort::default()).unwrap_err()
            };
            assert_eq!(run("exit 126"), "authorization was declined");
            assert_eq!(run("exit 127"), "authorization was declined");
            assert_eq!(
                run("false && echo ready; /nonexistent/cleanup; exit 1"),
                "could not create the network device"
            );
            assert_eq!(run("echo other"), "could not create the network device");
            let missing =
                summon(&mut Command::new("/nonexistent/helper"), &Abort::default()).unwrap_err();
            assert!(missing.contains("No such file"), "{missing}");
        }

        #[test]
        fn switching_off_stops_a_helper_that_still_waits_for_the_password() {
            let abort = Arc::new(Abort::default());
            let waiting = {
                let abort = abort.clone();
                thread::spawn(move || {
                    summon(Command::new("sh").args(["-c", "exec sleep 30"]), &abort)
                })
            };
            thread::sleep(Duration::from_millis(200));
            let cancelled = Instant::now();
            abort.cancel();
            assert!(waiting.join().unwrap().is_err());
            assert!(cancelled.elapsed() < Duration::from_secs(5));
            let late = Instant::now();
            assert!(summon(Command::new("sh").args(["-c", "exec sleep 30"]), &abort).is_err());
            assert!(late.elapsed() < Duration::from_secs(5));
        }

        #[test]
        fn a_helper_that_is_ready_ends_only_with_its_input() {
            let abort = Abort::default();
            let script = "echo ready; exec cat > /dev/null";
            let mut helper = summon(Command::new("sh").args(["-c", script]), &abort).unwrap();
            abort.cancel();
            thread::sleep(Duration::from_millis(100));
            assert_eq!(helper.try_wait().unwrap(), None);
            drop(helper.stdin.take());
            assert!(helper.wait().unwrap().success());
        }

        #[test]
        fn a_dropped_hold_remains_until_its_helper_has_ended() {
            let _alone = crate::multiplayer::tests::alone();
            let dir = tempfile::tempdir().unwrap();
            let done = dir.path().join("done");
            let script = format!("cat > /dev/null; sleep 0.3; touch '{}'", done.display());
            let mut command = Command::new("sh");
            command.args(["-c", &script]);
            let helper = command.stdin(Stdio::piped()).spawn().unwrap();
            drop(Hold(Some((helper, Remains::new()))));
            let deadline = Instant::now() + Duration::from_secs(5);
            while !crate::multiplayer::settled() {
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(1));
            }
            assert!(done.exists());
        }
    }
}

#[cfg(windows)]
mod device {
    use std::io;
    use std::net::{Ipv4Addr, UdpSocket};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::Duration;

    use network::Adapter;
    use network::adapter::Tap;

    use super::{failure, setup_failed};
    use crate::tap;

    const IN_USE: i32 = 31;
    const OPEN_CHECKS: u32 = 20;
    const OPEN_POLL: Duration = Duration::from_millis(50);
    const ADDRESS_CHECKS: u32 = 100;
    const ADDRESS_POLL: Duration = Duration::from_millis(200);

    pub struct Hold;

    #[derive(Default)]
    pub struct Abort(AtomicBool);

    impl Abort {
        pub fn cancel(&self) {
            self.0.store(true, Ordering::Relaxed);
        }

        pub fn cancelled(&self) -> bool {
            self.0.load(Ordering::Relaxed)
        }
    }

    fn instance() -> Result<String, String> {
        tap::installed().ok_or_else(|| setup_failed(&"adapter not installed"))
    }

    pub fn unprompted() -> bool {
        tap::installed().is_some()
    }

    pub fn check() -> Result<(), String> {
        if tap::installed().is_none() {
            tap::install()?;
        }
        instance().map(drop)
    }

    pub fn open(address: Ipv4Addr, abort: &Abort) -> Result<(Arc<dyn Adapter>, Hold), String> {
        let instance = instance()?;
        let busy = |error: &io::Error| error.raw_os_error() == Some(IN_USE);
        let mut checks = 1..OPEN_CHECKS;
        let device = loop {
            match Tap::open(&instance, address) {
                Err(error) if busy(&error) && !abort.cancelled() && checks.next().is_some() => {
                    thread::sleep(OPEN_POLL);
                }
                opened => break opened.map_err(|error| failure(abort, error.to_string()))?,
            }
        };
        for _ in 0..ADDRESS_CHECKS {
            if UdpSocket::bind((address, 0)).is_ok() {
                return Ok((Arc::new(device), Hold));
            }
            if abort.cancelled() {
                break;
            }
            thread::sleep(ADDRESS_POLL);
        }
        Err(failure(abort, "address not assigned".to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use super::*;

    #[test]
    fn network_events_read_as_plain_statements() {
        let message = |update| match translate(update) {
            Update::Failed(message) => message,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            message(network::Update::Refused(Refusal::Full)),
            "Network is full"
        );
        assert_eq!(
            message(network::Update::Refused(Refusal::Declined)),
            "Join request declined"
        );
        assert_eq!(message(network::Update::TimedOut), "Network join timed out");
        assert_eq!(
            message(network::Update::Removed),
            "Removed from the network"
        );
        assert_eq!(
            message(network::Update::Refused(Refusal::Address)),
            "Address already in use"
        );
        assert_eq!(
            message(network::Update::Refused(Refusal::Locked)),
            "Network is locked"
        );
        let detached = network::Update::Detached("gone".to_owned());
        assert_eq!(translate(detached), Update::Detached("gone".to_owned()));
    }

    static SETTLING: Mutex<()> = Mutex::new(());

    pub(super) fn alone() -> std::sync::MutexGuard<'static, ()> {
        SETTLING.lock().unwrap_or_else(PoisonError::into_inner)
    }

    struct Probe(Arc<AtomicBool>);

    impl Probe {
        fn see(&self, _: Update) {}
    }

    impl Drop for Probe {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_session_remains_until_its_threads_have_ended() {
        use std::time::{Duration, Instant};

        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path().join("asset"), dir.path().join("data"));
        std::fs::create_dir_all(&paths.data_root).unwrap();
        let _alone = alone();
        let gone = Arc::new(AtomicBool::new(false));
        let probe = Probe(gone.clone());
        let startup = start(&paths, "Xera", Arc::new(move |update| probe.see(update)));
        assert!(!settled());
        let session = startup().unwrap();
        assert!(!settled());
        drop(session);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !settled() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(1));
        }
        assert!(gone.load(Ordering::SeqCst));
    }

    #[test]
    fn a_start_counts_before_it_runs() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path().join("asset"), dir.path().join("data"));
        let _alone = alone();
        let startup = start(&paths, "Xera", Arc::new(|_| {}));
        assert!(!settled());
        drop(startup);
        assert!(settled());
    }

    #[test]
    fn the_network_takes_the_names_the_launcher_writes() {
        use crate::env::MAX_USERNAME_LENGTH;
        use crate::settings::clean_username;

        let longest = "n".repeat(MAX_USERNAME_LENGTH);
        for name in ["Xera", "A sh!", "x_y.z-9", "Ünal Ö", longest.as_str()] {
            let written = clean_username(name);
            assert_eq!(network::clip(&written), written);
        }
        assert_eq!(network::clip(&format!("{longest}n")), longest);
        assert_eq!(shown("A sh!"), "Ash");
        assert_eq!(shown("?!"), DEFAULT_USERNAME);
    }

    #[test]
    fn a_rejected_code_names_its_reason() {
        assert_eq!(readable("nonsense"), Err("Code is not valid".to_owned()));
        assert_eq!(rejection(Fault::Code), "Code is not valid");
        assert_eq!(rejection(Fault::Own), "Code is your own");
        assert_eq!(rejection(Fault::Limit), "Network limit reached");
    }
}
