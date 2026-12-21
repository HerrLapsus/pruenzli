fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "-V" || a == "--version") {
        println!("pruenzli {}", pruenzli_engine::engine_version());
        return;
    }
    println!(
        "pruenzli {} — Lean, pure-Rust agentic code review CLI",
        pruenzli_engine::engine_version()
    );
}
