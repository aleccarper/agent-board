mod bridge;
mod herdr;
mod cli;
mod files;
mod hooks;
mod identity;
mod remote;
mod s3;
mod store;
mod web;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("hook") {
        // INVARIANT: a hook never fails or blocks the session it runs in, so every error ends in a silent exit 0.
        let event = args.get(1).cloned().unwrap_or_default();
        let _ = std::panic::catch_unwind(|| {
            let _ = hooks::run(&event);
        });
        return;
    }
    if let Err(e) = cli::run(&args) {
        eprintln!("board: {e:#}");
        std::process::exit(1);
    }
}
