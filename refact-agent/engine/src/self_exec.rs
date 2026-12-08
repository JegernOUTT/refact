use std::ffi::OsStr;

pub const PYTHON_WORKER_ARG: &str = "--python-worker";

pub fn run_if_requested() {
    crate::host::worker_forward::read_worker_forward_token_at_startup();
    let role = std::env::args_os().nth(1);
    if let Some(run_worker) = match role.as_deref() {
        Some(arg) if arg == OsStr::new(PYTHON_WORKER_ARG) => {
            Some(refact_python_kernel::worker::run_worker_stdio as fn() -> std::io::Result<()>)
        }
        Some(arg) if arg == OsStr::new(refact_python_kernel::worker::ISOLATED_WORKER_ARG) => Some(
            refact_python_kernel::worker::run_isolated_worker_stdio as fn() -> std::io::Result<()>,
        ),
        _ => None,
    } {
        let status = match run_worker() {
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
