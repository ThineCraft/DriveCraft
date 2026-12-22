//! The named pipe desktop GridCraft talks to (D438): only the signed-in Windows user may
//! open it, and never from another computer. What is said over it is in `drivecraft::pipe`.

#![cfg(windows)]

use drivecraft::home::Home;
use drivecraft::pipe::{self, Holds};
use std::ffi::c_void;
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::core::{HSTRING, PWSTR};

/// The signed-in user's security identifier, as text.
fn current_user_sid() -> windows::core::Result<String> {
    // SAFETY: the token is closed and the string freed here; the buffer is u64 so that the
    // TOKEN_USER read from it is aligned, and is as large as Windows said it must be.
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)?;
        let mut size = 0u32;
        // Fails with "buffer too small", saying the size.
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut size);
        let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
        let got = GetTokenInformation(token, TokenUser, Some(buffer.as_mut_ptr().cast()), size, &mut size);
        let _ = CloseHandle(token);
        got?;
        let user = &*buffer.as_ptr().cast::<TOKEN_USER>();
        let mut text = PWSTR::null();
        ConvertSidToStringSidW(user.User.Sid, &mut text)?;
        let sid = text.to_string();
        LocalFree(Some(HLOCAL(text.0.cast())));
        Ok(sid?)
    }
}

/// A security descriptor whose access list has one entry: the current user.
struct OnlyMe(PSECURITY_DESCRIPTOR);

// SAFETY: the descriptor is a block of memory that nothing changes after it is made.
unsafe impl Send for OnlyMe {}

impl Drop for OnlyMe {
    fn drop(&mut self) {
        // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
        unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
    }
}

impl OnlyMe {
    fn new() -> windows::core::Result<Self> {
        // A protected access list (nothing inherited) giving this user everything.
        let sddl = HSTRING::from(format!("D:P(A;;GA;;;{})", current_user_sid()?));
        let mut sd = PSECURITY_DESCRIPTOR::default();
        // SAFETY: the text ends in a zero and `sd` receives memory freed on drop.
        unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(&sddl, SDDL_REVISION_1, &mut sd, None)? };
        Ok(Self(sd))
    }

    fn create(&self, name: &str, first: bool) -> io::Result<NamedPipeServer> {
        let mut attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0.0,
            bInheritHandle: false.into(),
        };
        // SAFETY: `attributes` and the descriptor it points to outlive the call.
        unsafe {
            ServerOptions::new()
                .first_pipe_instance(first)
                .reject_remote_clients(true)
                .create_with_security_attributes_raw(name, (&mut attributes as *mut SECURITY_ATTRIBUTES).cast::<c_void>())
        }
    }
}

/// How long to wait between tries at making the pipe: `first`, doubling up to `max`.
#[derive(Clone, Copy)]
pub struct Retry {
    pub first: Duration,
    pub max: Duration,
}

impl Default for Retry {
    fn default() -> Self {
        Self { first: Duration::from_secs(5), max: Duration::from_secs(30) }
    }
}

impl Retry {
    /// The wait that follows one of `wait`.
    pub fn after(&self, wait: Duration) -> Duration {
        (wait * 2).min(self.max)
    }
}

/// Counts a client for as long as its task lives.
struct Connected(Arc<AtomicUsize>);

impl Drop for Connected {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Serves the pipe, one task for each client. `released` is told which connections have
/// files to fetch again after a client has gone. While the pipe cannot be made (another
/// program has the name, say) it is tried again for ever; `state` is told the reason
/// when that starts, and `None` when the pipe is there again.
pub async fn serve(
    name: String,
    home: Arc<Home>,
    holds: Holds,
    retry: Retry,
    released: impl Fn(Vec<i64>) + Send + Sync + 'static,
    state: impl Fn(Option<&io::Error>),
) {
    let released = Arc::new(released);
    let clients = Arc::new(AtomicUsize::new(0));
    let mut security = None;
    let mut down = false;
    let mut wait = retry.first;
    loop {
        // The first instance claims the name. While clients are connected it is ours
        // already, and a further instance is made beside theirs.
        let made = match &security {
            Some(s) => OnlyMe::create(s, &name, clients.load(Ordering::SeqCst) == 0),
            None => OnlyMe::new().map_err(io::Error::other).and_then(|s| security.insert(s).create(&name, true)),
        };
        let server = match made {
            Ok(server) => server,
            Err(e) => {
                if !down {
                    down = true;
                    state(Some(&e));
                }
                tokio::time::sleep(wait).await;
                wait = retry.after(wait);
                continue;
            }
        };
        if down {
            down = false;
            state(None);
        }
        wait = retry.first;
        if server.connect().await.is_err() {
            continue;
        }
        // The client is served at once, whether or not the next instance can be made.
        clients.fetch_add(1, Ordering::SeqCst);
        let connected = Connected(clients.clone());
        let (home, holds, released) = (home.clone(), holds.clone(), released.clone());
        tokio::spawn(async move {
            let ids = pipe::serve(server, &home, holds).await;
            drop(connected);
            if !ids.is_empty() {
                released(ids);
            }
        });
    }
}
