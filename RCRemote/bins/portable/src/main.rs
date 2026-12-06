fn main() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let code = match args.next().as_deref() {
        Some("--version") => {
            println!("RCRemote {}", rcremote::VERSION_STR);
            return Ok(());
        }
        Some("--help" | "-h") => {
            println!("RCRemote  [--connect CODE]  [--version]");
            return Ok(());
        }
        Some("--connect") => args.next().ok_or("请提供连接码")?,
        _ => String::new(),
    };
    rcr::gui::run(code, String::new())
}
