fn main() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let code = match args.next().as_deref() {
        #[cfg(target_os = "linux")]
        Some("--share-x11") => {
            let usage = "用法: rcr-client --share-x11 --relay <地址:端口>";
            if args.next().as_deref() != Some("--relay") {
                return Err(usage.into());
            }
            let address = args.next().ok_or(usage)?;
            if args.next().is_some() {
                return Err(usage.into());
            }
            return rcr::linux_x11_host::run(&address);
        }
        Some("--version") => {
            println!("RCRemote {}", rcremote::VERSION_STR);
            return Ok(());
        }
        Some("--help" | "-h") => {
            println!("RCRemote  [--connect CODE]  [--version]");
            #[cfg(target_os = "linux")]
            println!("rcr-client --share-x11 --relay <地址:端口>");
            return Ok(());
        }
        Some("--connect") => args.next().ok_or("请提供连接码")?,
        _ => String::new(),
    };
    rcr::gui::run(code, String::new())
}
