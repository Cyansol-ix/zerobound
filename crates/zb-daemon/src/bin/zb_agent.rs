fn main() {
    if let Err(err) = zb_daemon::run_agent() {
        eprintln!("zb-agent error: {err}");
        std::process::exit(1);
    }
}
