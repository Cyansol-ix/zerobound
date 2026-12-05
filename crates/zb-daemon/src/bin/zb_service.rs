fn main() {
    if let Err(err) = zb_daemon::run_service() {
        eprintln!("zb-service error: {err}");
        std::process::exit(1);
    }
}
