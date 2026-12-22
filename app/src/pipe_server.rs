//! The named pipe desktop GridCraft talks to (D438): only the signed-in Windows user may
//! open it, and never from another computer. What is said over it is in `drivecraft::pipe`.

#![cfg(windows)]

use drivecraft::home::Home;
use drivecraft::pipe::{self, Holds};
use std::ffi::c_void;
use std::io;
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

/// Serves the pipe, one task for each client. `released` is told which connections have
/// files to fetch again after a client has gone. Returns only if the name cannot be taken,
/// for instance because another program already has it.
pub async fn serve(name: String, home: Arc<Home>, holds: Holds, released: impl Fn(Vec<i64>) + Send + Sync + 'static) -> io::Result<()> {
    let security = OnlyMe::new().map_err(io::Error::other)?;
    let released = Arc::new(released);
    let mut server = security.create(&name, true)?;
    loop {
        let connected = server.connect().await;
        // The next instance is made before this one is handed on, so the name never lapses.
        let next = loop {
            match security.create(&name, false) {
                Ok(next) => break next,
                Err(_) => tokio::time::sleep(Duration::from_secs(1)).await,
            }
        };
        let client = std::mem::replace(&mut server, next);
        if connected.is_err() {
            continue;
        }
        let (home, holds, released) = (home.clone(), holds.clone(), released.clone());
        tokio::spawn(async move {
            let ids = pipe::serve(client, &home, holds).await;
            if !ids.is_empty() {
                released(ids);
            }
        });
    }
}
