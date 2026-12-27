use crate::core::events::{CoreError, ProcessInfo};
use crate::core::pipeline::PlatformOps;
use crate::core::version::Version;
use std::collections::HashSet;
use std::ffi::{OsStr, c_void};
use std::fs;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_PARAMETER, GetLastError, HANDLE,
    INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC,
    DeleteObject, GetDIBits, GetObjectW, HBITMAP, HDC,
};
use windows_sys::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VS_FIXEDFILEINFO, VerQueryValueW,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    QueryFullProcessImageNameW, TerminateProcess, WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DestroyIcon, GetIconInfo, HICON, ICONINFO, PrivateExtractIconsW,
};

#[derive(Debug, Default, Clone, Copy)]
pub struct WindowsPlatform;

struct HandleGuard(HANDLE);

impl HandleGuard {
    fn new(handle: HANDLE) -> Option<Self> {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            None
        } else {
            Some(Self(handle))
        }
    }

    fn as_raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

impl PlatformOps for WindowsPlatform {
    fn read_exe_version(&self, exe_path: &Path) -> Version {
        read_exe_version_impl(exe_path)
    }

    fn find_running_in_root(
        &self,
        root: &Path,
        names: &[String],
    ) -> Result<Vec<ProcessInfo>, CoreError> {
        find_running_in_root_impl(root, names)
    }

    fn stop_processes(&self, pids: &[u32], timeout: Duration) -> Result<(), CoreError> {
        stop_processes_impl(pids, timeout)
    }

    fn run_installer(
        &self,
        setup_path: &Path,
        args: &str,
        timeout: Option<Duration>,
        on_wait: &mut dyn FnMut(),
    ) -> Result<crate::core::installer::InstallerOutcome, CoreError> {
        crate::core::installer::run_setup(setup_path, args, timeout, on_wait)
    }
}

fn to_wide_null(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

pub fn read_exe_version(exe_path: &Path) -> Version {
    read_exe_version_impl(exe_path)
}

struct IconGuard(HICON);

impl Drop for IconGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                DestroyIcon(self.0);
            }
        }
    }
}

struct BitmapGuard(HBITMAP);

impl Drop for BitmapGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                DeleteObject(self.0);
            }
        }
    }
}

struct DcGuard(HDC);

impl Drop for DcGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                DeleteDC(self.0);
            }
        }
    }
}

fn bitmap_dimensions(hbm: HBITMAP) -> Option<(u32, u32)> {
    if hbm.is_null() {
        return None;
    }
    let mut bmp: BITMAP = unsafe { std::mem::zeroed() };
    let copied = unsafe {
        GetObjectW(
            hbm,
            std::mem::size_of::<BITMAP>() as i32,
            (&raw mut bmp).cast::<c_void>(),
        )
    };
    if copied == 0 || bmp.bmWidth <= 0 || bmp.bmHeight == 0 {
        return None;
    }
    Some((bmp.bmWidth as u32, bmp.bmHeight.unsigned_abs()))
}

fn read_dib_bgra(hdc: HDC, hbm: HBITMAP, w: u32, h: u32) -> Option<Vec<u8>> {
    let len = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
    let mut buf = vec![0u8; len];
    let mut bmi: BITMAPINFO = unsafe { std::mem::zeroed() };
    bmi.bmiHeader = BITMAPINFOHEADER {
        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: w as i32,
        biHeight: -(h as i32),
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB,
        ..unsafe { std::mem::zeroed() }
    };
    let lines = unsafe {
        GetDIBits(
            hdc,
            hbm,
            0,
            h,
            buf.as_mut_ptr().cast::<c_void>(),
            &raw mut bmi,
            DIB_RGB_COLORS,
        )
    };
    if lines == 0 {
        return None;
    }
    Some(buf)
}

pub fn extract_exe_icon(path: &Path, size: u32) -> Option<(u32, u32, Vec<u8>)> {
    let icon_dim = i32::try_from(size).ok().filter(|&s| s > 0)?;
    let wide_path = to_wide_null(path.as_os_str());

    let mut raw_icon: HICON = std::ptr::null_mut();
    let mut icon_id: u32 = 0;
    let extracted = unsafe {
        PrivateExtractIconsW(
            wide_path.as_ptr(),
            0,
            icon_dim,
            icon_dim,
            &raw mut raw_icon,
            &raw mut icon_id,
            1,
            0,
        )
    };
    let icon = IconGuard(raw_icon);
    if extracted != 1 || icon.0.is_null() {
        return None;
    }

    let mut info: ICONINFO = unsafe { std::mem::zeroed() };
    if unsafe { GetIconInfo(icon.0, &raw mut info) } == 0 {
        return None;
    }
    let color_bm = BitmapGuard(info.hbmColor);
    let mask_bm = BitmapGuard(info.hbmMask);

    let hdc = DcGuard(unsafe { CreateCompatibleDC(std::ptr::null_mut()) });
    if hdc.0.is_null() {
        return None;
    }

    if !color_bm.0.is_null() {
        let (w, h) = bitmap_dimensions(color_bm.0)?;
        let mut rgba = read_dib_bgra(hdc.0, color_bm.0, w, h)?;
        for px in rgba.chunks_exact_mut(4) {
            px.swap(0, 2);
        }
        let has_alpha = rgba.chunks_exact(4).any(|px| px[3] != 0);
        if !has_alpha && !mask_bm.0.is_null() {
            if let Some(mask) = read_dib_bgra(hdc.0, mask_bm.0, w, h) {
                for (px, m) in rgba.chunks_exact_mut(4).zip(mask.chunks_exact(4)) {
                    px[3] = if m[0] == 0 { 255 } else { 0 };
                }
            }
        }
        Some((w, h, rgba))
    } else {
        let (w, mask_h) = bitmap_dimensions(mask_bm.0)?;
        let h = mask_h / 2;
        if h == 0 {
            return None;
        }
        let full = read_dib_bgra(hdc.0, mask_bm.0, w, mask_h)?;
        let half = (w as usize) * (h as usize) * 4;
        let (and_mask, xor_mask) = full.split_at(half);
        let mut rgba = vec![0u8; half];
        for ((dst, src), m) in rgba
            .chunks_exact_mut(4)
            .zip(xor_mask.chunks_exact(4))
            .zip(and_mask.chunks_exact(4))
        {
            dst[0] = src[2];
            dst[1] = src[1];
            dst[2] = src[0];
            dst[3] = if m[0] == 0 { 255 } else { 0 };
        }
        Some((w, h, rgba))
    }
}

fn read_exe_version_impl(exe_path: &Path) -> Version {
    let wide_path = to_wide_null(exe_path.as_os_str());

    let size = unsafe { GetFileVersionInfoSizeW(wide_path.as_ptr(), std::ptr::null_mut()) };
    if size == 0 {
        return Version::ZERO;
    }

    let word_len = (size as usize).div_ceil(4);
    let mut buffer = vec![0u32; word_len];
    let ok = unsafe {
        GetFileVersionInfoW(
            wide_path.as_ptr(),
            0,
            size,
            buffer.as_mut_ptr().cast::<c_void>(),
        )
    };
    if ok == 0 {
        return Version::ZERO;
    }

    let block = buffer.as_ptr().cast::<c_void>();
    if let Some(version) = query_product_version_string(block) {
        return version;
    }

    query_fixed_file_version(block).unwrap_or(Version::ZERO)
}

fn query_product_version_string(block: *const c_void) -> Option<Version> {
    let trans_sub_block = to_wide_null(OsStr::new("\\VarFileInfo\\Translation"));
    let mut trans_ptr: *mut c_void = std::ptr::null_mut();
    let mut trans_len: u32 = 0;

    let mut codepages: Vec<String> = Vec::with_capacity(2);
    let has_trans = unsafe {
        VerQueryValueW(
            block,
            trans_sub_block.as_ptr(),
            &mut trans_ptr,
            &mut trans_len,
        )
    };
    if has_trans != 0 && !trans_ptr.is_null() && trans_len >= 4 {
        let [lang, cp] = unsafe { std::ptr::read_unaligned(trans_ptr.cast::<[u16; 2]>()) };
        codepages.push(format!("{lang:04x}{cp:04x}"));
    }
    if !codepages.iter().any(|c| c.eq_ignore_ascii_case("040904b0")) {
        codepages.push("040904b0".to_string());
    }

    for cp in codepages {
        let sub_block = to_wide_null(OsStr::new(&format!("\\StringFileInfo\\{cp}\\ProductVersion")));
        let mut val_ptr: *mut c_void = std::ptr::null_mut();
        let mut val_len: u32 = 0;
        let ok = unsafe { VerQueryValueW(block, sub_block.as_ptr(), &mut val_ptr, &mut val_len) };
        if ok != 0 && !val_ptr.is_null() && val_len > 0 {
            let wide: Vec<u16> = (0..val_len as usize)
                .map(|i| unsafe { val_ptr.cast::<u16>().add(i).read_unaligned() })
                .take_while(|&c| c != 0)
                .collect();
            let text = String::from_utf16_lossy(&wide);
            if let Some(version) = Version::parse(&text) {
                return Some(version);
            }
        }
    }

    None
}

fn query_fixed_file_version(block: *const c_void) -> Option<Version> {
    let root_sub_block = to_wide_null(OsStr::new("\\"));
    let mut ptr: *mut c_void = std::ptr::null_mut();
    let mut len: u32 = 0;

    let ok = unsafe { VerQueryValueW(block, root_sub_block.as_ptr(), &mut ptr, &mut len) };
    if ok == 0 || ptr.is_null() || (len as usize) < std::mem::size_of::<VS_FIXEDFILEINFO>() {
        return None;
    }

    let fixed = unsafe { std::ptr::read_unaligned(ptr.cast::<VS_FIXEDFILEINFO>()) };
    if fixed.dwSignature != 0xFEEF_04BD {
        return None;
    }

    Some(Version([
        (fixed.dwProductVersionMS >> 16) & 0xFFFF,
        fixed.dwProductVersionMS & 0xFFFF,
        (fixed.dwProductVersionLS >> 16) & 0xFFFF,
        fixed.dwProductVersionLS & 0xFFFF,
    ]))
}

fn normalize_windows_path(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy().replace('/', "\\");
    let lower = raw.to_lowercase();
    let stripped = if let Some(rest) = lower.strip_prefix(r"\\?\unc\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = lower.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        lower
    };
    PathBuf::from(stripped)
}

fn path_is_inside_root(candidate: &Path, root: &Path) -> bool {
    if root.as_os_str().is_empty() {
        return false;
    }
    let norm_candidate = normalize_windows_path(candidate);
    let norm_root = normalize_windows_path(root);
    norm_candidate.starts_with(&norm_root)
}

fn wide_z_to_string(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

fn query_process_image_path(handle: HANDLE) -> Option<PathBuf> {
    let mut capacity: usize = 512;
    loop {
        let mut buf = vec![0u16; capacity];
        let mut size = capacity as u32;
        let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut size) };
        if ok != 0 {
            let path_str = String::from_utf16_lossy(&buf[..size as usize]);
            return Some(PathBuf::from(path_str));
        }
        let err = unsafe { GetLastError() };
        if err == ERROR_INSUFFICIENT_BUFFER && capacity < 32768 {
            capacity *= 2;
            continue;
        }
        return None;
    }
}

fn process_matches(
    exe_name: &str,
    image_path: &Path,
    root: &Path,
    names: &[String],
    self_name: Option<&str>,
) -> bool {
    if !path_is_inside_root(image_path, root) {
        return false;
    }
    if names.is_empty() {
        return !self_name.is_some_and(|me| me.eq_ignore_ascii_case(exe_name));
    }
    names.iter().any(|n| n.eq_ignore_ascii_case(exe_name))
}

fn find_running_in_root_impl(root: &Path, names: &[String]) -> Result<Vec<ProcessInfo>, CoreError> {
    let resolved_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let current_pid = std::process::id();
    let self_name = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()));

    let snapshot = HandleGuard::new(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) })
        .ok_or_else(|| {
            let err = unsafe { GetLastError() };
            CoreError::new(
                "Could not list running processes.",
                format!("CreateToolhelp32Snapshot failed with Win32 error {err}"),
            )
        })?;

    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;

    let mut processes = Vec::new();
    let mut has_entry = unsafe { Process32FirstW(snapshot.as_raw(), &mut entry) } != 0;
    while has_entry {
        let pid = entry.th32ProcessID;
        if pid != 0 && pid != 4 && pid != current_pid {
            let exe_name = wide_z_to_string(&entry.szExeFile);
            let name_ok = names.is_empty()
                || names.iter().any(|n| n.eq_ignore_ascii_case(&exe_name));
            if name_ok {
                if let Some(proc_handle) =
                    HandleGuard::new(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) })
                {
                    if let Some(image_path) = query_process_image_path(proc_handle.as_raw()) {
                        if process_matches(
                            &exe_name,
                            &image_path,
                            &resolved_root,
                            names,
                            self_name.as_deref(),
                        ) {
                            processes.push(ProcessInfo {
                                name: exe_name,
                                pid,
                                path: image_path.to_string_lossy().into_owned(),
                            });
                        }
                    }
                }
            }
        }
        has_entry = unsafe { Process32NextW(snapshot.as_raw(), &mut entry) } != 0;
    }

    processes.sort_by_key(|p| p.pid);
    Ok(processes)
}

fn stop_processes_impl(pids: &[u32], timeout: Duration) -> Result<(), CoreError> {
    if pids.is_empty() {
        return Ok(());
    }

    let deadline = Instant::now() + timeout;
    let current_pid = std::process::id();
    let mut seen = HashSet::new();
    let mut handles: Vec<(u32, HandleGuard)> = Vec::new();
    let mut remaining: Vec<u32> = Vec::new();

    for &pid in pids {
        if pid == 0 || pid == 4 || pid == current_pid || !seen.insert(pid) {
            continue;
        }

        match HandleGuard::new(unsafe { OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, 0, pid) }) {
            Some(guard) => {
                unsafe {
                    let _ = TerminateProcess(guard.as_raw(), 1);
                }
                handles.push((pid, guard));
            }
            None => {
                let err = unsafe { GetLastError() };
                if err != ERROR_INVALID_PARAMETER {
                    remaining.push(pid);
                }
            }
        }
    }

    for (pid, guard) in handles {
        let wait_ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .min(u128::from(u32::MAX - 1)) as u32;

        let wait_status = unsafe { WaitForSingleObject(guard.as_raw(), wait_ms) };
        if wait_status != WAIT_OBJECT_0 {
            remaining.push(pid);
        }
    }

    if remaining.is_empty() {
        Ok(())
    } else {
        Err(CoreError::new(
            "Could not close all running processes.",
            format!("Remaining or failed PIDs: {:?}", remaining),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn read_exe_version_reads_real_vectorcraft_if_present() {
        let root = Path::new(r"C:\vectorcraft");
        if !root.join("vectorcraft.exe").is_file() {
            return;
        }
        let platform = WindowsPlatform;
        let version = platform.read_exe_version(&root.join("vectorcraft.exe"));
        assert!(version > Version::ZERO, "expected > Version::ZERO, got {version}");
    }

    #[test]
    fn read_exe_version_returns_zero_for_missing_or_non_pe() {
        let platform = WindowsPlatform;
        let dir = tempdir().expect("tempdir");
        let exe = dir.path().join("vectorcraft.exe");
        assert_eq!(platform.read_exe_version(&exe), Version::ZERO);

        fs::write(&exe, b"not a PE file").expect("write dummy");
        assert_eq!(platform.read_exe_version(&exe), Version::ZERO);
    }

    #[test]
    fn normalize_windows_path_handles_extended_and_unc_prefixes() {
        assert_eq!(
            normalize_windows_path(Path::new(r"\\?\C:\VectorCraft\vectorcraft.exe")),
            PathBuf::from(r"c:\vectorcraft\vectorcraft.exe")
        );
        assert_eq!(
            normalize_windows_path(Path::new(r"\\?\UNC\Server\Share\VectorCraft.exe")),
            PathBuf::from(r"\\server\share\vectorcraft.exe")
        );
        assert_eq!(
            normalize_windows_path(Path::new("C:/VectorCraft/bin/")),
            PathBuf::from(r"c:\vectorcraft\bin\")
        );
    }

    #[test]
    fn path_is_inside_root_rejects_sibling_directories() {
        let root = Path::new(r"\\?\C:\vectorcraft");
        assert!(path_is_inside_root(
            Path::new(r"C:\VectorCraft\vectorcraft.exe"),
            root
        ));
        assert!(path_is_inside_root(
            Path::new(r"C:\vectorcraft\sub\vectorcraft-cli.exe"),
            root
        ));
        assert!(!path_is_inside_root(
            Path::new(r"C:\vectorcraft2\vectorcraft.exe"),
            root
        ));
        assert!(!path_is_inside_root(
            Path::new(r"C:\vectorcraft\vectorcraft.exe"),
            Path::new("")
        ));
    }

    #[test]
    fn process_matches_applies_root_names_and_self_exclusion() {
        let root = Path::new(r"C:\apps\demo");
        let none: Vec<String> = vec![];
        let me = Some("craft-updater.exe");
        assert!(process_matches("otra.exe", Path::new(r"C:\apps\demo\sub\otra.exe"), root, &none, me));
        assert!(!process_matches(
            "craft-updater.exe",
            Path::new(r"C:\apps\demo\craft-updater.exe"),
            root,
            &none,
            me
        ));
        assert!(!process_matches("otra.exe", Path::new(r"C:\apps\demo2\otra.exe"), root, &none, me));

        let named = vec!["vectorcraft.exe".to_string()];
        assert!(process_matches("VectorCraft.exe", Path::new(r"C:\apps\demo\VectorCraft.exe"), root, &named, me));
        assert!(!process_matches("otra.exe", Path::new(r"C:\apps\demo\otra.exe"), root, &named, me));
    }

    #[test]
    fn find_running_in_root_succeeds_and_excludes_self() {
        let platform = WindowsPlatform;
        let current_pid = std::process::id();
        let dir = tempdir().expect("tempdir");
        let found = platform
            .find_running_in_root(dir.path(), &[])
            .expect("find_running_in_root should succeed");
        assert!(found.iter().all(|p| p.pid != current_pid));
    }

    #[test]
    fn stop_processes_empty_slice_returns_ok() {
        let platform = WindowsPlatform;
        assert!(platform.stop_processes(&[], Duration::from_secs(1)).is_ok());
    }

    #[test]
    fn stop_processes_terminates_controlled_child_process() {
        use std::process::{Command, Stdio};

        let mut child = Command::new("ping")
            .args(["-n", "30", "127.0.0.1"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn ping.exe");

        let pid = child.id();
        assert!(
            matches!(child.try_wait(), Ok(None)),
            "child process {pid} should be alive before stop_processes"
        );

        let platform = WindowsPlatform;
        let result = platform.stop_processes(&[pid], Duration::from_secs(5));
        assert!(result.is_ok(), "stop_processes failed: {result:?}");

        let status = child.try_wait().expect("try_wait after stop_processes");
        assert!(
            status.is_some(),
            "child process {pid} should have exited after stop_processes"
        );
    }

    #[test]
    fn extract_exe_icon_reads_explorer_and_rejects_missing_path() {
        let size = 32;
        let (w, h, rgba) = extract_exe_icon(Path::new(r"C:\Windows\explorer.exe"), size)
            .expect("explorer.exe should have an icon");
        assert_eq!(w, size);
        assert_eq!(h, size);
        assert_eq!(rgba.len(), (size * size * 4) as usize);
        assert!(rgba.chunks_exact(4).any(|px| px[3] != 0));

        assert!(extract_exe_icon(Path::new(r"C:\Windows\no_existe_esta_app.exe"), size).is_none());
    }
}
