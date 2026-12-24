//! The process around the protocol: where its bytes go, and when it ends.

use std::fs::File;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, ReadBuf};
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};

const PARENT_CHECK: Duration = Duration::from_secs(1);

/// Takes stdout for the protocol. Whatever else writes to stdout from now on lands on stderr.
#[cfg(unix)]
pub fn take_stdout() -> io::Result<File> {
    use std::os::fd::FromRawFd;

    let private = unsafe { libc::fcntl(libc::STDOUT_FILENO, libc::F_DUPFD_CLOEXEC, 3) };
    if private < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the descriptor was just created and nothing else owns it.
    let private = unsafe { File::from_raw_fd(private) };
    if unsafe { libc::dup2(libc::STDERR_FILENO, libc::STDOUT_FILENO) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(private)
}

/// Takes stdout for the protocol. Whatever else writes to stdout from now on lands on stderr.
#[cfg(windows)]
pub fn take_stdout() -> io::Result<File> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use windows_sys::Win32::Foundation::{DuplicateHandle, DUPLICATE_SAME_ACCESS};
    use windows_sys::Win32::System::Console::{SetStdHandle, STD_OUTPUT_HANDLE};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    // Every child gets all inheritable handles, and a daemon that kept the editor's stdout would
    // keep the editor waiting for its end. Below, this handle stops being a standard one.
    crate::daemon::client::isolate_launcher_pipes()?;
    let mut private = std::ptr::null_mut();
    let duplicated = unsafe {
        let process = GetCurrentProcess();
        DuplicateHandle(
            process,
            io::stdout().as_raw_handle(),
            process,
            &mut private,
            0,
            0,
            DUPLICATE_SAME_ACCESS,
        )
    };
    if duplicated == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the handle was just created and nothing else owns it.
    let private = unsafe { File::from_raw_handle(private) };
    if unsafe { SetStdHandle(STD_OUTPUT_HANDLE, io::stderr().as_raw_handle()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(private)
}

/// The client's side of the protocol. It ends when the client closes it or when `stop` is cancelled,
/// and cancels `ended` either way.
pub struct Input<R> {
    inner: R,
    stopped: Pin<Box<WaitForCancellationFutureOwned>>,
    ended: CancellationToken,
}

impl<R> Input<R> {
    pub fn new(inner: R, stop: CancellationToken, ended: CancellationToken) -> Self {
        Self {
            inner,
            stopped: Box::pin(stop.cancelled_owned()),
            ended,
        }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for Input<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        use std::future::Future;

        if self.stopped.as_mut().poll(cx).is_ready() {
            self.ended.cancel();
            return Poll::Ready(Ok(()));
        }
        let before = buf.filled().len();
        let read = Pin::new(&mut self.inner).poll_read(cx, buf);
        match &read {
            Poll::Ready(Ok(())) if buf.filled().len() > before => {}
            Poll::Ready(_) => self.ended.cancel(),
            Poll::Pending => {}
        }
        read
    }
}

/// Resolves when the process is told to stop.
pub async fn stop_signal() {
    tokio::select! {
        () = crate::daemon::wait_for_signal() => {}
        () = hangup() => {}
    }
}

/// The terminal or the session of the editor ended.
#[cfg(unix)]
async fn hangup() {
    use tokio::signal::unix::{signal, SignalKind};

    match signal(SignalKind::hangup()) {
        Ok(mut hangup) => {
            hangup.recv().await;
        }
        Err(_) => std::future::pending().await,
    }
}

#[cfg(not(unix))]
async fn hangup() {
    std::future::pending().await
}

/// Resolves when the process that started this one is gone. An editor that is killed together with
/// its launcher script may leave stdin open.
#[cfg(unix)]
pub async fn parent_exit() {
    let parent = unsafe { libc::getppid() };
    if parent <= 1 {
        return std::future::pending().await;
    }
    let mut check = tokio::time::interval(PARENT_CHECK);
    loop {
        check.tick().await;
        if unsafe { libc::getppid() } != parent {
            return;
        }
    }
}

/// Resolves when the process that started this one is gone. An editor that is killed together with
/// its launcher script may leave stdin open.
#[cfg(windows)]
pub async fn parent_exit() {
    let Some(parent) = ParentProcess::open() else {
        return std::future::pending().await;
    };
    let mut check = tokio::time::interval(PARENT_CHECK);
    loop {
        check.tick().await;
        if parent.has_exited() {
            return;
        }
    }
}

#[cfg(windows)]
struct ParentProcess(std::os::windows::io::OwnedHandle);

#[cfg(windows)]
impl ParentProcess {
    fn open() -> Option<Self> {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
            TH32CS_SNAPPROCESS,
        };
        use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE};

        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if snapshot == INVALID_HANDLE_VALUE {
            return None;
        }
        // SAFETY: the snapshot was just created and nothing else owns it.
        let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut found = unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) } != 0;
        while found && entry.th32ProcessID != std::process::id() {
            found = unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) } != 0;
        }
        if !found {
            return None;
        }
        let parent = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, entry.th32ParentProcessID) };
        // SAFETY: the handle was just opened and nothing else owns it.
        (!parent.is_null()).then(|| Self(unsafe { OwnedHandle::from_raw_handle(parent) }))
    }

    fn has_exited(&self) -> bool {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
        use windows_sys::Win32::System::Threading::WaitForSingleObject;

        unsafe { WaitForSingleObject(self.0.as_raw_handle(), 0) == WAIT_OBJECT_0 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn the_input_ends_when_the_client_closes_it_or_when_told_to_stop() {
        for close in [true, false] {
            let (mut client, server) = tokio::io::duplex(64);
            let (stop, ended) = (CancellationToken::new(), CancellationToken::new());
            let mut input = Input::new(server, stop.clone(), ended.clone());
            client.write_all(b"hello").await.unwrap();
            let mut read = [0; 5];
            input.read_exact(&mut read).await.unwrap();
            assert_eq!(&read, b"hello");
            assert!(!ended.is_cancelled());

            let rest = tokio::spawn(async move {
                let mut rest = Vec::new();
                input.read_to_end(&mut rest).await.map(|_| rest)
            });
            if close {
                drop(client);
            } else {
                stop.cancel();
            }
            let rest = tokio::time::timeout(Duration::from_secs(5), rest).await;
            assert_eq!(rest.unwrap().unwrap().unwrap(), b"");
            assert!(ended.is_cancelled());
        }
    }

    /// A daemon that inherited it would keep the editor waiting for the end of the output.
    #[cfg(windows)]
    #[test]
    fn children_do_not_inherit_the_stdout_of_the_protocol() {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::{
            GetHandleInformation, SetHandleInformation, HANDLE_FLAG_INHERIT,
        };
        use windows_sys::Win32::System::Console::{SetStdHandle, STD_OUTPUT_HANDLE};

        let (_reader, writer) = io::pipe().unwrap();
        let (editors, previous) = (writer.as_raw_handle(), io::stdout().as_raw_handle());
        unsafe {
            let inherit = HANDLE_FLAG_INHERIT;
            assert_ne!(SetHandleInformation(editors, inherit, inherit), 0);
            assert_ne!(SetStdHandle(STD_OUTPUT_HANDLE, editors), 0);
        }
        let taken = take_stdout();
        assert_ne!(unsafe { SetStdHandle(STD_OUTPUT_HANDLE, previous) }, 0);
        let taken = taken.unwrap();
        for handle in [editors, taken.as_raw_handle()] {
            let mut flags = 0;
            assert_ne!(unsafe { GetHandleInformation(handle, &mut flags) }, 0);
            assert_eq!(flags & HANDLE_FLAG_INHERIT, 0);
        }
    }
}
