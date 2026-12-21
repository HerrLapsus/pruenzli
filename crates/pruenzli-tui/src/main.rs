fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "-V" || a == "--version") {
        println!("pruenzli-tui {}", pruenzli_engine::engine_version());
        return;
    }
    println!(
        "pruenzli-tui {} — Standalone keyboard-first ratatui client",
        pruenzli_engine::engine_version()
    );
}
