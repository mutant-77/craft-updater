use crate::core::events::CoreError;
use std::fs;
use std::path::Path;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InstallerOutcome {
    pub exit_code: Option<u32>,
    pub timed_out: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallerExit {
    Success,
    SuccessRestartRequired,
    Failure,
}

pub fn classify_exit_code(code: u32) -> InstallerExit {
    match code {
        0 => InstallerExit::Success,
        3010 | 1641 => InstallerExit::SuccessRestartRequired,
        _ => InstallerExit::Failure,
    }
}

/// Replaces every `{folder}` placeholder with the installation folder.
pub fn substitute_folder(args: &str, folder: &Path) -> String {
    args.replace("{folder}", &folder.display().to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallerFlavor {
    Inno,
    Nsis,
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

fn contains_utf16le(haystack: &[u8], needle: &str) -> bool {
    let pattern: Vec<u8> = needle
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    contains_bytes(haystack, &pattern)
}

/// Looks for well-known installer engine signatures inside the downloaded setup.
pub fn detect_flavor(setup_path: &Path) -> Result<Option<InstallerFlavor>, CoreError> {
    let bytes = fs::read(setup_path).map_err(|e| {
        CoreError::new(
            "Could not inspect the downloaded installer.",
            format!("read {}: {e}", setup_path.display()),
        )
    })?;

    let is_inno = contains_bytes(&bytes, b"Inno Setup Setup Data")
        || contains_bytes(&bytes, b"Inno Setup")
        || contains_utf16le(&bytes, "Inno Setup");
    if is_inno {
        return Ok(Some(InstallerFlavor::Inno));
    }

    if contains_bytes(&bytes, b"NullsoftInst") || contains_bytes(&bytes, b"Nullsoft.NSIS") {
        return Ok(Some(InstallerFlavor::Nsis));
    }

    Ok(None)
}

/// Built-in arguments that always direct the installer to `folder`.
pub fn preset_args(flavor: InstallerFlavor, silent: bool, folder: &Path) -> String {
    let folder = folder.display();
    match (flavor, silent) {
        (InstallerFlavor::Inno, true) => {
            format!(
                "/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /DIR=\"{folder}\" /MERGETASKS=\"!desktopicon\""
            )
        }
        (InstallerFlavor::Inno, false) => format!("/DIR=\"{folder}\""),
        (InstallerFlavor::Nsis, true) => format!("/S /D={folder}"),
        (InstallerFlavor::Nsis, false) => format!("/D={folder}"),
    }
}

#[cfg(windows)]
pub fn run_setup(
    setup_path: &Path,
    args: &str,
    timeout: Option<Duration>,
    on_wait: &mut dyn FnMut(),
) -> Result<InstallerOutcome, CoreError> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_CANCELLED, ERROR_ELEVATION_REQUIRED, GetLastError, HANDLE, WAIT_FAILED,
        WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::Com::{
        COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
    };
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject};
    use windows_sys::Win32::UI::Shell::{
        SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{SW_HIDE, SW_SHOWNORMAL};

    fn to_wide_null(value: &OsStr) -> Vec<u16> {
        value.encode_wide().chain(std::iter::once(0)).collect()
    }

    struct ComGuard(bool);
    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }

    struct HandleGuard(HANDLE);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { CloseHandle(self.0) };
            }
        }
    }

    let _com = ComGuard({
        let hr = unsafe {
            CoInitializeEx(
                std::ptr::null(),
                (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
            )
        };
        hr >= 0
    });

    let verb = to_wide_null(OsStr::new("open"));
    let file = to_wide_null(setup_path.as_os_str());
    let trimmed_args = args.trim();
    let params = (!trimmed_args.is_empty()).then(|| to_wide_null(OsStr::new(trimmed_args)));
    let directory = setup_path
        .parent()
        .map(|dir| to_wide_null(dir.as_os_str()));

    let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    info.fMask = SEE_MASK_NOCLOSEPROCESS;
    info.lpVerb = verb.as_ptr();
    info.lpFile = file.as_ptr();
    info.lpParameters = params.as_ref().map_or(std::ptr::null(), |p| p.as_ptr());
    info.lpDirectory = directory.as_ref().map_or(std::ptr::null(), |d| d.as_ptr());
    info.nShow = if timeout.is_some() {
        SW_HIDE
    } else {
        SW_SHOWNORMAL
    };

    let started = unsafe { ShellExecuteExW(&mut info) };
    if started == 0 {
        let code = unsafe { GetLastError() };
        let (message, kind) = match code {
            ERROR_CANCELLED => (
                "Administrator permission is required to run the installer, or the prompt was cancelled.",
                "UAC prompt cancelled",
            ),
            ERROR_ELEVATION_REQUIRED => (
                "Administrator permission is required to run the installer.",
                "elevation required",
            ),
            _ => ("Could not start the installer.", "ShellExecuteExW failed"),
        };
        return Err(CoreError::new(
            message,
            format!(
                "{kind}: Win32 error {code} while starting {}",
                setup_path.display()
            ),
        ));
    }

    if info.hProcess.is_null() {
        return Err(CoreError::new(
            "The installer started, but Windows did not provide a process to wait for.",
            format!(
                "ShellExecuteExW returned no process handle for {}",
                setup_path.display()
            ),
        ));
    }
    let process = HandleGuard(info.hProcess);

    on_wait();

    let wait_timeout = match timeout {
        None => INFINITE,
        Some(limit) => (limit.as_millis().min((INFINITE - 1) as u128)) as u32,
    };
    let waited = unsafe { WaitForSingleObject(process.0, wait_timeout) };
    if waited == WAIT_TIMEOUT {
        return Ok(InstallerOutcome {
            exit_code: None,
            timed_out: true,
        });
    }
    if waited == WAIT_FAILED {
        let code = unsafe { GetLastError() };
        return Err(CoreError::new(
            "Could not wait for the installer to finish.",
            format!("WaitForSingleObject failed with Win32 error {code}"),
        ));
    }

    let mut exit_code: u32 = 0;
    let ok = unsafe { GetExitCodeProcess(process.0, &mut exit_code) };
    if ok == 0 {
        let code = unsafe { GetLastError() };
        return Err(CoreError::new(
            "Could not read the installer exit code.",
            format!("GetExitCodeProcess failed with Win32 error {code}"),
        ));
    }

    Ok(InstallerOutcome {
        exit_code: Some(exit_code),
        timed_out: false,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        InstallerExit, InstallerFlavor, classify_exit_code, detect_flavor, preset_args,
        substitute_folder,
    };
    use std::fs;
    use std::path::Path;
    use tempfile::TempDir;

    #[test]
    fn exit_codes_are_classified() {
        assert_eq!(classify_exit_code(0), InstallerExit::Success);
        assert_eq!(classify_exit_code(3010), InstallerExit::SuccessRestartRequired);
        assert_eq!(classify_exit_code(1641), InstallerExit::SuccessRestartRequired);
        assert_eq!(classify_exit_code(1), InstallerExit::Failure);
        assert_eq!(classify_exit_code(1603), InstallerExit::Failure);
    }

    #[test]
    fn folder_placeholder_is_replaced_everywhere() {
        let args = substitute_folder(
            "/VERYSILENT /DIR=\"{folder}\" /LOG={folder}\\install.log",
            Path::new(r"C:\Apps\Demo"),
        );
        assert_eq!(
            args,
            r#"/VERYSILENT /DIR="C:\Apps\Demo" /LOG=C:\Apps\Demo\install.log"#
        );
        assert_eq!(substitute_folder("/S", Path::new(r"C:\Apps\Demo")), "/S");
    }

    #[test]
    fn presets_always_pass_the_app_folder() {
        let folder = Path::new(r"C:\Apps\Demo");
        assert_eq!(
            preset_args(InstallerFlavor::Inno, true, folder),
            r#"/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /DIR="C:\Apps\Demo" /MERGETASKS="!desktopicon""#
        );
        assert_eq!(
            preset_args(InstallerFlavor::Inno, false, folder),
            r#"/DIR="C:\Apps\Demo""#
        );
        assert_eq!(
            preset_args(InstallerFlavor::Nsis, true, folder),
            r"/S /D=C:\Apps\Demo"
        );
        assert_eq!(
            preset_args(InstallerFlavor::Nsis, false, folder),
            r"/D=C:\Apps\Demo"
        );
    }

    #[test]
    fn detects_inno_and_nsis_signatures() {
        let dir = TempDir::new().unwrap();
        let write = |name: &str, bytes: &[u8]| {
            let path = dir.path().join(name);
            fs::write(&path, bytes).unwrap();
            path
        };

        let inno = write("inno.exe", b"MZ...Inno Setup Setup Data (6.5.0)...");
        assert_eq!(detect_flavor(&inno).unwrap(), Some(InstallerFlavor::Inno));

        let utf16: Vec<u8> = "Inno Setup"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        let inno_utf16 = write("inno-utf16.exe", &[b"MZ".as_slice(), &utf16].concat());
        assert_eq!(
            detect_flavor(&inno_utf16).unwrap(),
            Some(InstallerFlavor::Inno)
        );

        let nsis = write("nsis.exe", b"MZ...NullsoftInst...");
        assert_eq!(detect_flavor(&nsis).unwrap(), Some(InstallerFlavor::Nsis));

        let unknown = write("other.exe", b"MZ...custom bootstrapper...");
        assert_eq!(detect_flavor(&unknown).unwrap(), None);
    }

    #[cfg(windows)]
    #[test]
    fn shell_execute_reports_the_process_exit_code() {
        let Some(comspec) = std::env::var_os("ComSpec") else {
            return;
        };
        let mut waited = false;
        let outcome = super::run_setup(
            Path::new(&comspec),
            "/C exit 7",
            Some(std::time::Duration::from_secs(20)),
            &mut || waited = true,
        )
        .unwrap();
        assert!(waited);
        assert!(!outcome.timed_out);
        assert_eq!(outcome.exit_code, Some(7));
    }
}
