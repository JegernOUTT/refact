use std::ffi::OsStr;

pub const PYTHON_WORKER_ARG: &str = "--python-worker";

pub fn run_if_requested() {
    crate::daemon::proxy::read_worker_forward_token_at_startup();
    if std::env::args_os().nth(1).as_deref() == Some(OsStr::new(PYTHON_WORKER_ARG)) {
        let status = match refact_python_kernel::worker::run_worker_stdio() {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("{error}");
                1
            }
        };
        std::process::exit(status);
    }
    refact_python_kernel::client::capture_running_image();
}
