//! Minimal HTTPS GET over WinHTTP: system proxy settings and certificate store, no extra
//! dependencies. Used by the update check.

use std::ffi::c_void;

use anyhow::{anyhow, bail, Result};
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders,
    WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetTimeouts,
    INTERNET_DEFAULT_HTTPS_PORT, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
    WINHTTP_ACCESS_TYPE_DEFAULT_PROXY, WINHTTP_FLAG_REFRESH, WINHTTP_FLAG_SECURE,
    WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
};

struct Handle(*mut c_void);

impl Handle {
    fn new(h: *mut c_void, what: &str) -> Result<Self> {
        if h.is_null() {
            Err(describe(what, windows::core::Error::from_win32()))
        } else {
            Ok(Self(h))
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            let _ = WinHttpCloseHandle(self.0);
        }
    }
}

/// Turns WinHTTP error codes (12xxx, no system message text) into readable errors.
fn describe(what: &str, e: windows::core::Error) -> anyhow::Error {
    let code = (e.code().0 as u32) & 0xFFFF;
    let text = match code {
        12002 => "превышено время ожидания".to_string(),
        12007 => "не удалось найти сервер (нет интернета?)".to_string(),
        12029 | 12030 => "нет соединения с сервером".to_string(),
        12038 | 12037 | 12044 | 12045 | 12175 => "ошибка проверки сертификата сервера".to_string(),
        _ => {
            let m = e.message();
            if m.trim().is_empty() {
                format!("код {code}")
            } else {
                m.trim().to_string()
            }
        }
    };
    anyhow!("{what}: {text}")
}

/// Splits `https://host[:port]/path` into host, port and path.
fn split_url(url: &str) -> Result<(&str, u16, &str)> {
    let Some(rest) = url.strip_prefix("https://") else {
        bail!("поддерживаются только адреса https: {url}");
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (
            h,
            p.parse()
                .map_err(|_| anyhow!("неверный порт в адресе {url}"))?,
        ),
        None => (authority, INTERNET_DEFAULT_HTTPS_PORT),
    };
    if host.is_empty() {
        bail!("неверный адрес {url}");
    }
    Ok((host, port, path))
}

fn query_number(request: &Handle, info: u32) -> Option<u64> {
    let mut value = 0u32;
    let mut len = std::mem::size_of::<u32>() as u32;
    unsafe {
        WinHttpQueryHeaders(
            request.0,
            info | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(&mut value as *mut u32 as *mut c_void),
            &mut len,
            std::ptr::null_mut(),
        )
    }
    .ok()
    .map(|()| value as u64)
}

/// Downloads `url`, passing the body to `on_data` piece by piece. Fails on non-200
/// responses or when `on_data` fails.
pub fn get(url: &str, on_data: &mut dyn FnMut(&[u8]) -> Result<()>) -> Result<()> {
    let (host, port, path) = split_url(url)?;
    let agent = HSTRING::from(format!("MyDesk/{}", env!("CARGO_PKG_VERSION")));
    unsafe {
        // The automatic proxy type needs Windows 8.1; fall back to the WinHTTP proxy.
        let mut session = WinHttpOpen(
            &agent,
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        );
        if session.is_null() {
            session = WinHttpOpen(
                &agent,
                WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
                PCWSTR::null(),
                PCWSTR::null(),
                0,
            );
        }
        let session = Handle::new(session, "WinHTTP")?;
        let _ = WinHttpSetTimeouts(session.0, 15_000, 15_000, 30_000, 30_000);
        let connect = Handle::new(
            WinHttpConnect(session.0, &HSTRING::from(host), port, 0),
            host,
        )?;
        let request = Handle::new(
            WinHttpOpenRequest(
                connect.0,
                w!("GET"),
                &HSTRING::from(path),
                PCWSTR::null(),
                PCWSTR::null(),
                std::ptr::null(),
                WINHTTP_FLAG_SECURE | WINHTTP_FLAG_REFRESH,
            ),
            host,
        )?;
        WinHttpSendRequest(request.0, None, None, 0, 0, 0).map_err(|e| describe(host, e))?;
        WinHttpReceiveResponse(request.0, std::ptr::null_mut()).map_err(|e| describe(host, e))?;
        let status = query_number(&request, WINHTTP_QUERY_STATUS_CODE).unwrap_or(0);
        if status != 200 {
            bail!("{url}: ответ сервера {status}");
        }
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let mut read = 0u32;
            WinHttpReadData(
                request.0,
                buf.as_mut_ptr() as *mut c_void,
                buf.len() as u32,
                &mut read,
            )
            .map_err(|e| describe(host, e))?;
            if read == 0 {
                return Ok(());
            }
            on_data(&buf[..read as usize])?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_urls() {
        assert_eq!(
            split_url("https://desk.example.com/download/latest.json").unwrap(),
            ("desk.example.com", 443, "/download/latest.json")
        );
        assert_eq!(split_url("https://h:8443").unwrap(), ("h", 8443, "/"));
        assert!(split_url("http://h/").is_err());
        assert!(split_url("https://h:x/").is_err());
    }
}
