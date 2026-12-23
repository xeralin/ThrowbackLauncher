fn main() {
    let version = include_str!("../../app/VERSION").trim();
    let mut parts = version
        .split('.')
        .map(|part| part.parse::<u64>().expect("version part"));
    let mut number = || parts.next().unwrap_or(0);
    let packed = number() << 48 | number() << 32 | number() << 16 | number();
    winresource::WindowsResource::new()
        .set("ProductName", "Liberator")
        .set("FileDescription", "Liberator")
        .set("FileVersion", version)
        .set("ProductVersion", version)
        .set_version_info(winresource::VersionInfo::FILEVERSION, packed)
        .set_version_info(winresource::VersionInfo::PRODUCTVERSION, packed)
        .compile()
        .expect("windows resource");
}
