//! Local benchmark server (used by scripts/bench.sh).
//!   cargo run --release -p testkit -- --size-mb 200 --per-conn-mbps 2 --port 8000
//!   then download http://127.0.0.1:8000/file.bin

fn main() {
    let mut cfg = testkit::Cfg::new(100 << 20);
    let mut port = 8000u16;
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        let mut val = || it.next().and_then(|v| v.parse::<f64>().ok()).unwrap_or_else(|| usage(&a));
        match a.as_str() {
            "--size-mb" => cfg.size = (val() * 1048576.0) as u64,
            "--per-conn-mbps" => cfg.bps = (val() * 1048576.0) as u64,
            "--max-conns" => (cfg.max_active, cfg.retry_after) = (val() as usize, 1),
            "--port" => port = val() as u16,
            _ => usage(&a),
        }
    }
    let srv = testkit::serve_on(("127.0.0.1", port), cfg).expect("bind");
    println!("serving {}", srv.url("file.bin"));
    std::thread::park();
}

fn usage(arg: &str) -> ! {
    eprintln!("bad argument {arg}\nusage: testkit [--size-mb N] [--per-conn-mbps N] [--max-conns N] [--port N]");
    std::process::exit(2);
}
