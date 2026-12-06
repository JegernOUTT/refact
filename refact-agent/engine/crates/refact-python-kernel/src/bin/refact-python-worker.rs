fn main() {
    use refact_python_kernel::worker;

    let result = if std::env::args().nth(1).as_deref() == Some(worker::ISOLATED_WORKER_ARG) {
        worker::run_isolated_worker_stdio()
    } else {
        worker::run_worker_stdio()
    };
    if let Err(e) = result {
        eprintln!("python worker: {e}");
        std::process::exit(1);
    }
}
