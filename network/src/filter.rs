use std::time::{Duration, Instant};

pub const DISCOVERY: u16 = 1200;
pub const MATCH: u16 = 3074;
const DISCOVERY_Y5S3: u16 = 6200;
const SEARCH_MEMORY: Duration = Duration::from_secs(60);

#[derive(Default)]
pub struct Filter {
    searches: Vec<(u16, Instant)>,
}

fn discovery(port: u16) -> bool {
    port == DISCOVERY || port == DISCOVERY_Y5S3
}

fn game(port: u16) -> bool {
    discovery(port) || port == MATCH
}

impl Filter {
    pub fn outbound(&mut self, from: u16, to: u16, now: Instant) -> bool {
        if discovery(to) {
            self.searches
                .retain(|(port, since)| *port != from && fresh(*since, now));
            self.searches.push((from, now));
        }
        game(to) || discovery(from)
    }

    pub fn inbound(&self, from: u16, to: u16, now: Instant) -> bool {
        let searching = |(port, since): &(u16, Instant)| *port == to && fresh(*since, now);
        game(to) || discovery(from) && self.searches.iter().any(searching)
    }
}

fn fresh(since: Instant, now: Instant) -> bool {
    now.duration_since(since) < SEARCH_MEMORY
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEARCHES: [u16; 2] = [DISCOVERY, DISCOVERY_Y5S3];

    #[test]
    fn the_game_ports_pass_in_both_directions() {
        let mut filter = Filter::default();
        let now = Instant::now();
        assert!(filter.outbound(MATCH, MATCH, now));
        assert!(filter.inbound(MATCH, MATCH, now));
        for search in SEARCHES {
            assert!(filter.outbound(50000, search, now));
            assert!(filter.inbound(50000, search, now));
            assert!(filter.outbound(search, 50000, now));
        }
    }

    #[test]
    fn other_services_stay_unreachable() {
        let mut filter = Filter::default();
        let now = Instant::now();
        for port in [53, 137, 445, 1900, 3389, 5353, 50000] {
            assert!(!filter.inbound(MATCH, port, now));
            assert!(
                SEARCHES
                    .iter()
                    .all(|search| !filter.inbound(*search, port, now))
            );
            assert!(!filter.inbound(port, port, now));
            assert!(!filter.outbound(MATCH, port, now));
        }
    }

    #[test]
    fn a_host_reply_only_reaches_a_port_that_searched() {
        for search in SEARCHES {
            let mut filter = Filter::default();
            let now = Instant::now();
            assert!(filter.outbound(50000, search, now));
            assert!(filter.inbound(search, 50000, now));
            assert!(!filter.inbound(search, 50001, now));
            assert!(!filter.inbound(MATCH + 1, 50000, now));
        }
    }

    #[test]
    fn a_search_is_forgotten_after_a_minute() {
        let mut filter = Filter::default();
        let now = Instant::now();
        filter.outbound(50000, DISCOVERY, now);
        let later = now + SEARCH_MEMORY;
        assert!(!filter.inbound(DISCOVERY, 50000, later));
        filter.outbound(50001, DISCOVERY, later);
        assert_eq!(filter.searches.len(), 1);
        filter.outbound(50001, DISCOVERY, later);
        assert_eq!(filter.searches.len(), 1);
    }
}
