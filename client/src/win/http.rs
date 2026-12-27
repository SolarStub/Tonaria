//! Minimal HTTPS GET client backed by Windows WinHTTP (zero external TLS/HTTP crates).
//!
//! Isolated in `win/` per project boundaries. Used solely by the portable
//! self-updater (`crate::updater`) to fetch `latest.json` and `Tonaria.exe`
//! from GitHub Releases over HTTPS with automatic system proxy support.

use std::ffi::c_void;

use windows::core::PCWSTR;
use windows::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpCrackUrl, WinHttpOpen, WinHttpOpenRequest,
    WinHttpQueryDataAvailable, WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse,
    WinHttpSendRequest, WinHttpSetTimeouts, URL_COMPONENTS, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
    WINHTTP_FLAG_SECURE, WINHTTP_QUERY_CONTENT_LENGTH, WINHTTP_QUERY_FLAG_NUMBER,
    WINHTTP_QUERY_STATUS_CODE,
};

struct HandleGuard(*mut c_void);

impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}

fn wide_z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Perform an HTTPS GET request and return the response body up to `max_bytes`.
pub fn https_get(url: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
    https_get_with_progress(url, max_bytes, |_, _| {})
}

/// Perform an HTTPS GET request, reporting `(downloaded_bytes, total_bytes)`
/// after each chunk up to `max_bytes`.
pub fn https_get_with_progress(
    url: &str,
    max_bytes: usize,
    mut on_progress: impl FnMut(usize, Option<usize>),
) -> Result<Vec<u8>, String> {
    if !url.starts_with("https://") {
        return Err("only https:// URLs are allowed".to_string());
    }

    let url_w = wide_z(url);
    let mut host_buf = vec![0u16; 256];
    let mut path_buf = vec![0u16; 2048];
    let mut parts = URL_COMPONENTS {
        dwStructSize: std::mem::size_of::<URL_COMPONENTS>() as u32,
        lpszHostName: windows::core::PWSTR(host_buf.as_mut_ptr()),
        dwHostNameLength: host_buf.len() as u32,
        lpszUrlPath: windows::core::PWSTR(path_buf.as_mut_ptr()),
        dwUrlPathLength: path_buf.len() as u32,
        ..Default::default()
    };

    unsafe {
        WinHttpCrackUrl(&url_w[..url_w.len() - 1], 0, &mut parts)
            .map_err(|err| format!("WinHttpCrackUrl: {err}"))?;
    }

    let host_len = parts.dwHostNameLength as usize;
    let path_len = parts.dwUrlPathLength as usize;
    let mut host_z = host_buf[..host_len].to_vec();
    host_z.push(0);
    let mut path_z = if path_len > 0 {
        path_buf[..path_len].to_vec()
    } else {
        vec![b'/' as u16]
    };
    path_z.push(0);

    let agent = wide_z(&format!("Tonaria/{}", env!("CARGO_PKG_VERSION")));
    let verb = wide_z("GET");
    let headers = wide_z("Accept: application/json, application/octet-stream\r\n");

    unsafe {
        let session = WinHttpOpen(
            PCWSTR(agent.as_ptr()),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        );
        if session.is_null() {
            return Err("WinHttpOpen failed".to_string());
        }
        let _session_guard = HandleGuard(session);
        let _ = WinHttpSetTimeouts(session, 5_000, 5_000, 10_000, 15_000);

        let connect = WinHttpConnect(session, PCWSTR(host_z.as_ptr()), parts.nPort, 0);
        if connect.is_null() {
            return Err("WinHttpConnect failed".to_string());
        }
        let _connect_guard = HandleGuard(connect);

        let request = WinHttpOpenRequest(
            connect,
            PCWSTR(verb.as_ptr()),
            PCWSTR(path_z.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        );
        if request.is_null() {
            return Err("WinHttpOpenRequest failed".to_string());
        }
        let _req_guard = HandleGuard(request);

        WinHttpSendRequest(request, Some(&headers[..headers.len() - 1]), None, 0, 0, 0)
            .map_err(|err| format!("WinHttpSendRequest: {err}"))?;

        WinHttpReceiveResponse(request, std::ptr::null_mut())
            .map_err(|err| format!("WinHttpReceiveResponse: {err}"))?;

        let mut status: u32 = 0;
        let mut status_len = std::mem::size_of::<u32>() as u32;
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&mut status as *mut u32).cast()),
            &mut status_len,
            std::ptr::null_mut(),
        )
        .map_err(|err| format!("WinHttpQueryHeaders: {err}"))?;
        if status != 200 {
            return Err(format!("HTTP {status}"));
        }

        let mut content_len: u32 = 0;
        let mut content_len_size = std::mem::size_of::<u32>() as u32;
        let total_bytes = if WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_CONTENT_LENGTH | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&mut content_len as *mut u32).cast()),
            &mut content_len_size,
            std::ptr::null_mut(),
        )
        .is_ok()
            && content_len > 0
        {
            Some(content_len as usize)
        } else {
            None
        };
        on_progress(0, total_bytes);

        let mut body = Vec::new();
        loop {
            let mut avail: u32 = 0;
            WinHttpQueryDataAvailable(request, &mut avail)
                .map_err(|err| format!("WinHttpQueryDataAvailable: {err}"))?;
            if avail == 0 {
                break;
            }
            if body.len().saturating_add(avail as usize) > max_bytes {
                return Err(format!("response exceeds {max_bytes} byte limit"));
            }
            let start = body.len();
            body.resize(start + avail as usize, 0);
            let mut read: u32 = 0;
            WinHttpReadData(request, body[start..].as_mut_ptr().cast(), avail, &mut read)
                .map_err(|err| format!("WinHttpReadData: {err}"))?;
            body.truncate(start + read as usize);
            if read == 0 {
                break;
            }
            on_progress(body.len(), total_bytes);
        }
        Ok(body)
    }
}
