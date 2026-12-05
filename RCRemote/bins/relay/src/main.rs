//! RCRemote 中继服务器（独立构建版）
//!
//! 真正的实现放在 `rcremote::relay`，这样单文件版 `rcr.exe --relay-server`
//! 与这个独立 exe 跑的是同一份代码，不会出现"两个实现行为不一致"的坑。
//!
//! 用法:
//!   rcrrelay.exe --port 9100 [--max-rooms 256] [--verbose]

fn main() {
    let mut port: u16 = 9100;
    let mut max_rooms: usize = 256;
    let mut verbose = false;
    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--port" | "-p" => {
                i += 1;
                port = args.get(i).and_then(|v| v.parse().ok()).unwrap_or(9100);
            }
            "--max-rooms" => {
                i += 1;
                max_rooms = args.get(i).and_then(|v| v.parse().ok()).unwrap_or(256);
            }
            "--verbose" | "-v" => verbose = true,
            "--help" | "-h" => {
                println!("RCRemote 中继服务器 v{}", rcremote::VERSION_STR);
                println!("用法: rcrrelay.exe --port 9100 [--max-rooms 256] [--verbose]");
                return;
            }
            _ => {}
        }
        i += 1;
    }

    println!("==============================================");
    println!(" RCRemote 中继服务器 v{}", rcremote::VERSION_STR);
    println!(" 监听端口 : {port}");
    println!(" 最大房间 : {max_rooms}");
    println!(" 说明     : 仅转发字节流，不解密、不落盘");
    println!("==============================================");

    if let Err(e) = rcremote::relay::serve(port, max_rooms, verbose) {
        eprintln!("{e}");
        std::process::exit(1);
    }
}
