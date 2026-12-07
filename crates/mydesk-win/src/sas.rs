//! Secure Attention Sequence (Ctrl+Alt+Del).
//!
//! `SendSAS` only works from a service, so the agent asks the MyDesk service over a
//! SYSTEM-only named pipe; the service calls `SendSAS(FALSE)`.

use std::io::Write;

use anyhow::{anyhow, bail, Context, Result};
use windows::core::{s, w};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

pub const SERVICE_PIPE: &str = r"\\.\pipe\mydesk_service";
pub const SAS_REQUEST: &[u8] = b"sas\n";

/// Calls `SendSAS(FALSE)`; works only inside the service process.
pub fn send_sas_direct() -> Result<()> {
    unsafe {
        let lib = LoadLibraryW(w!("sas.dll")).context("sas.dll")?;
        let proc =
            GetProcAddress(lib, s!("SendSAS")).ok_or_else(|| anyhow!("SendSAS not found"))?;
        let send_sas: unsafe extern "system" fn(i32) = std::mem::transmute(proc);
        send_sas(0);
    }
    Ok(())
}

/// Asks the service to generate Ctrl+Alt+Del.
pub fn send_sas() -> Result<()> {
    let mut pipe = std::fs::OpenOptions::new()
        .write(true)
        .open(SERVICE_PIPE)
        .map_err(|e| {
            anyhow!("Ctrl+Alt+Del доступен только при установленной службе MyDesk ({e})")
        })?;
    pipe.write_all(SAS_REQUEST)?;
    pipe.flush()?;
    Ok(())
}

pub fn check_request(buf: &[u8]) -> Result<()> {
    if buf.starts_with(SAS_REQUEST) {
        Ok(())
    } else {
        bail!("unknown service request")
    }
}
