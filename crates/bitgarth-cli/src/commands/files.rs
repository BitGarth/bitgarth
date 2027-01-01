use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use tempfile::NamedTempFile;

use crate::context::CliError;

#[derive(Clone, Copy)]
pub(super) enum Policy {
    Csv { overwrite: bool },
    New,
}

#[derive(Clone, Copy)]
enum Check {
    Preflight,
    Save,
}

impl Check {
    fn invalid_type(self, file: &Path, preflight: &str) -> CliError {
        let message = match self {
            Self::Preflight => preflight,
            Self::Save => "The destination has an unsupported file type",
        };
        CliError::Usage(format!("{message}: {}.", file.display()))
    }
}

impl Policy {
    fn overwrite(self) -> bool {
        matches!(self, Self::Csv { overwrite: true })
    }

    fn collision(self, file: &Path, check: Check) -> CliError {
        let recovery = match (self, check) {
            (Self::Csv { .. }, _) => " Choose another --output or explicitly request --overwrite.",
            (Self::New, Check::Preflight) => " Choose a new file.",
            // A new-file save can follow a successful API mutation.
            (Self::New, Check::Save) => "",
        };
        CliError::Usage(format!(
            "The destination already exists: {}.{recovery}",
            file.display()
        ))
    }

    fn io_failure(self, error: CliError) -> CliError {
        // Archive writes historically reported filesystem failures with exit 1.
        match (self, error) {
            (Self::New, CliError::Usage(message)) => CliError::Failed(message),
            (_, error) => error,
        }
    }
}

pub(super) struct Destination {
    // Keep the caller's spelling for feedback, including relative paths and links.
    pub(super) file: PathBuf,
    target: PathBuf,
    policy: Policy,
}

/// Preflight an output path. `suggested` supplies a validated filename for directory or default output.
pub(super) fn destination(
    output: Option<&Path>,
    suggested: impl FnOnce() -> Result<String, CliError>,
    policy: Policy,
) -> Result<Destination, CliError> {
    if let Some(path) = output {
        let target = resolve(path, policy)?;
        if !entry_metadata(&target, path, Check::Preflight)?.is_some_and(|meta| meta.is_dir()) {
            return Destination::checked(path.to_owned(), target, policy);
        }
    }
    let file = output.unwrap_or(Path::new("")).join(suggested()?);
    let target = resolve(&file, policy)?;
    Destination::checked(file, target, policy)
}

impl Destination {
    fn checked(file: PathBuf, target: PathBuf, policy: Policy) -> Result<Self, CliError> {
        let destination = Self {
            file,
            target,
            policy,
        };
        destination.check_file(Check::Preflight)?;
        Ok(destination)
    }

    pub(super) fn save(
        &self,
        write: impl FnOnce(&mut fs::File) -> io::Result<()>,
    ) -> Result<(), CliError> {
        self.recheck_file()?;
        CANCELLED.store(false, Ordering::Relaxed);
        let _restore = interrupt::install()
            .map_err(|error| file_error("prepare to save", &self.file, error))?;
        let mut staged = NamedTempFile::new_in(parent(&self.target))
            .map_err(|error| file_error("create a staging file for", &self.file, error))?;
        #[cfg(windows)]
        crate::profiles::windows_acl::protect_current_user(staged.path())
            .map_err(|error| file_error("protect the staging file for", &self.file, error))?;
        write(staged.as_file_mut()).map_err(|error| file_error("write", &self.file, error))?;
        staged
            .as_file_mut()
            .flush()
            .map_err(|error| file_error("flush", &self.file, error))?;
        staged
            .as_file()
            .sync_all()
            .map_err(|error| file_error("sync", &self.file, error))?;
        self.publish(staged)
    }

    fn check_file(&self, check: Check) -> Result<(), CliError> {
        if let Some(meta) = entry_metadata(&self.target, &self.file, check)? {
            if !meta.is_file() {
                return Err(
                    check.invalid_type(&self.file, "Choose a regular file as the destination")
                );
            }
            if !self.policy.overwrite() {
                return Err(self.policy.collision(&self.file, check));
            }
        }
        Ok(())
    }

    fn recheck_file(&self) -> Result<(), CliError> {
        self.check_file(Check::Save)
            .map_err(|error| self.policy.io_failure(error))
    }

    fn publish(&self, staged: NamedTempFile) -> Result<(), CliError> {
        // Refuse a link or special file that appeared at the resolved path during staging.
        self.recheck_file()?;
        if CANCELLED.load(Ordering::Relaxed) {
            return Err(CliError::Failed(format!(
                "Cancelled while saving {}.",
                self.file.display()
            )));
        }
        self.persist(staged)
    }

    fn persist(&self, staged: NamedTempFile) -> Result<(), CliError> {
        if self.policy.overwrite() {
            staged
                .persist(&self.target)
                .map_err(|error| file_error("save", &self.file, error.error))?;
        } else {
            staged.persist_noclobber(&self.target).map_err(|error| {
                if error.error.kind() == io::ErrorKind::AlreadyExists {
                    self.policy
                        .io_failure(self.policy.collision(&self.file, Check::Save))
                } else {
                    file_error("save", &self.file, error.error)
                }
            })?;
        }
        Ok(())
    }
}

fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

// Resolve before staging so an atomic rename replaces the target and leaves
// every link intact. A missing leaf is allowed only under an existing directory.
fn resolve(path: &Path, policy: Policy) -> Result<PathBuf, CliError> {
    if let Some(meta) = entry_metadata(path, path, Check::Preflight)? {
        return fs::canonicalize(path).map_err(|error| {
            if meta.is_symlink() && matches!(policy, Policy::Csv { .. }) {
                CliError::Usage(format!(
                    "Choose a symlink to an existing file or directory: {}.",
                    path.display()
                ))
            } else {
                file_error("resolve", path, error)
            }
        });
    }
    let missing_dir = || {
        policy.io_failure(CliError::Usage(format!(
            "Choose an existing output directory for {}.",
            path.display()
        )))
    };
    let name = path.file_name().ok_or_else(missing_dir)?;
    // A trailing separator or "/." requests a directory, even when it is missing.
    if path.components().as_path().as_os_str() != path.as_os_str() {
        return Err(missing_dir());
    }
    let dir = fs::canonicalize(parent(path)).map_err(|error| match error.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => missing_dir(),
        _ => file_error("resolve the output directory for", path, error),
    })?;
    Ok(dir.join(name))
}

fn entry_metadata(
    path: &Path,
    file: &Path,
    check: Check,
) -> Result<Option<fs::Metadata>, CliError> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(file_error("inspect", file, error)),
    };
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if !meta.is_symlink() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(
                check.invalid_type(file, "Choose a regular file, directory or symbolic link")
            );
        }
    }
    if !meta.is_dir() && !meta.is_file() && !meta.is_symlink() {
        return Err(check.invalid_type(file, "Choose a regular file or directory"));
    }
    Ok(Some(meta))
}

pub(super) fn file_error(operation: &str, path: &Path, error: io::Error) -> CliError {
    let reason = io_reason(&error);
    CliError::Failed(format!(
        "Could not {operation} {}: {reason}",
        path.display()
    ))
}

pub(super) fn io_reason(error: &io::Error) -> String {
    // Custom I/O wrappers (including tempfile's) can contain paths or contents.
    if error.get_ref().is_some() {
        error.kind().to_string()
    } else {
        error.to_string()
    }
}

// The CLI runs one command per process. Signal handlers only set this flag so
// the normal return path drops the private staging file before restoring them.
static CANCELLED: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
mod interrupt {
    use super::{CANCELLED, Ordering, io};

    pub(super) struct Restore(Vec<(libc::c_int, libc::sigaction)>);

    extern "C" fn cancel(_: libc::c_int) {
        CANCELLED.store(true, Ordering::Relaxed);
    }

    pub(super) fn install() -> io::Result<Restore> {
        let mut restore = Restore(Vec::new());
        // SAFETY: the handler has the single-argument ABI and only sets an atomic.
        // Both sigaction records are valid for the duration of each call.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = cancel as *const () as libc::sighandler_t;
            libc::sigemptyset(&mut action.sa_mask);
            for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
                let mut previous = std::mem::zeroed();
                if libc::sigaction(signal, &action, &mut previous) != 0 {
                    return Err(io::Error::last_os_error());
                }
                restore.0.push((signal, previous));
            }
        }
        Ok(restore)
    }

    impl Drop for Restore {
        fn drop(&mut self) {
            for (signal, previous) in &self.0 {
                // SAFETY: restore the action captured for this signal at installation.
                unsafe { libc::sigaction(*signal, previous, std::ptr::null_mut()) };
            }
        }
    }
}

#[cfg(windows)]
mod interrupt {
    use super::{CANCELLED, Ordering, io};
    use windows_sys::Win32::System::Console::{
        CTRL_BREAK_EVENT, CTRL_C_EVENT, SetConsoleCtrlHandler,
    };

    pub(super) struct Restore;

    extern "system" fn cancel(event: u32) -> i32 {
        if matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT) {
            CANCELLED.store(true, Ordering::Relaxed);
            return 1;
        }
        0
    }

    pub(super) fn install() -> io::Result<Restore> {
        // SAFETY: the callback and atomic both live for the entire process.
        if unsafe { SetConsoleCtrlHandler(Some(cancel), 1) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Restore)
    }

    impl Drop for Restore {
        fn drop(&mut self) {
            // SAFETY: unregister exactly the callback registered above.
            unsafe { SetConsoleCtrlHandler(Some(cancel), 0) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn select(path: &Path, overwrite: bool) -> io::Result<Destination> {
        destination(
            Some(path),
            || Ok("statement.csv".into()),
            Policy::Csv { overwrite },
        )
        .map_err(|error| io::Error::other(error.to_string()))
    }

    #[test]
    fn rejects_missing_output_directories() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        for name in ["missing/", "missing/.", "missing/file"] {
            let path = temp.path().join(name);
            for (policy, code) in [(Policy::Csv { overwrite: false }, 2), (Policy::New, 1)] {
                let result = destination(Some(&path), || Ok("statement.csv".into()), policy);
                let Err(error) = result else {
                    return Err(io::Error::other("the output directory must exist"));
                };
                assert_eq!(error.exit_code(), code, "{error}");
                assert!(error.to_string().contains(&path.display().to_string()));
            }
        }
        assert_eq!(fs::read_dir(temp.path())?.count(), 0);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn linked_directories_accept_suggested_and_explicit_names() -> io::Result<()> {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir()?;
        let link = temp.path().join("link");
        fs::create_dir(temp.path().join("books"))?;
        symlink("books", &link)?;
        for dir in [&link, &link.join("")] {
            assert_eq!(select(dir, false)?.file, link.join("statement.csv"));
        }
        symlink("missing", link.join("statement.csv"))?;
        assert!(select(&link, false).is_err());
        let file = link.join("custom.csv");
        let output = destination(
            Some(&file),
            || Err(CliError::Failed("Invalid suggestion".into())),
            Policy::Csv { overwrite: false },
        )
        .map_err(|error| io::Error::other(error.to_string()))?;
        assert_eq!(output.file, file);
        assert_eq!(
            output.target,
            fs::canonicalize(temp.path().join("books"))?.join("custom.csv")
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn refuses_broken_links_loops_and_special_files() -> io::Result<()> {
        use std::os::unix::{fs::symlink, net::UnixListener};
        let temp = tempfile::tempdir()?;
        let dangling = temp.path().join("dangling");
        let cycle = temp.path().join("cycle");
        let socket = temp.path().join("socket");
        let linked_socket = temp.path().join("linked-socket");
        symlink("missing", &dangling)?;
        symlink("cycle", &cycle)?;
        let _listener = UnixListener::bind(&socket)?;
        symlink("socket", &linked_socket)?;
        for path in [&dangling, &cycle] {
            let Err(error) = destination(Some(path), || Ok("statement.csv".into()), Policy::New)
            else {
                return Err(io::Error::other("an unresolved link must fail preflight"));
            };
            assert_eq!(error.exit_code(), 1, "{error}");
            assert!(error.to_string().contains(&path.display().to_string()));
        }
        for path in [
            dangling.join("file"),
            dangling,
            cycle,
            socket,
            linked_socket,
            "/dev/null".into(),
        ] {
            let result = select(&path, false);
            assert!(
                matches!(result, Err(error)
                if error.to_string().contains(&path.display().to_string())),
                "{path:?}"
            );
        }
        assert!(!temp.path().join("missing").exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn failed_write_through_link_cleans_up_in_target_directory() -> io::Result<()> {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir()?;
        let dir = temp.path().join("books");
        fs::create_dir(&dir)?;
        let file = temp.path().join("latest.csv");
        symlink("books/year.csv", &file)?;
        fs::write(dir.join("year.csv"), b"prior")?;
        let output = select(&file, true)?;
        assert_eq!(output.target, fs::canonicalize(dir.join("year.csv"))?);
        let mut temporary_name = String::new();
        let result = output.save(|staged| {
            assert_eq!(fs::read_dir(&dir)?.count(), 2);
            for entry in fs::read_dir(&dir)? {
                let name = entry?.file_name();
                if name != "year.csv" {
                    temporary_name = name.to_string_lossy().into_owned();
                }
            }
            staged.write_all(b"partial")?;
            Err(io::Error::new(
                io::ErrorKind::WriteZero,
                format!("failure at {temporary_name}"),
            ))
        });
        let Err(error) = result else {
            return Err(io::Error::other("the failed write was published"));
        };
        assert_eq!(error.exit_code(), 1);
        let message = error.to_string();
        assert!(message.contains(&file.display().to_string()), "{message}");
        assert!(!temporary_name.is_empty());
        assert!(!message.contains(&temporary_name), "{message}");
        assert_eq!(fs::read_link(&file)?, Path::new("books/year.csv"));
        assert_eq!(fs::read(&file)?, b"prior");
        assert_eq!(fs::read_dir(dir)?.count(), 1);
        Ok(())
    }

    #[test]
    fn late_creation_does_not_clobber() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let file = temp.path().join("./books.csv");
        for (policy, code) in [(Policy::Csv { overwrite: false }, 2), (Policy::New, 1)] {
            for created_after_recheck in [false, true] {
                let output = destination(Some(&file), || Ok("statement.csv".into()), policy)
                    .map_err(|error| io::Error::other(error.to_string()))?;
                let target = output.target.clone();
                let staged = NamedTempFile::new_in(temp.path())?;
                let temporary_name = staged.path().to_string_lossy().into_owned();
                fs::write(&target, b"another process")?;
                let result = if created_after_recheck {
                    // Enter after the recheck to exercise the filesystem's final no-clobber check.
                    output.persist(staged)
                } else {
                    output.publish(staged)
                };
                let Err(error) = result else {
                    return Err(io::Error::other("late collision must stop publication"));
                };
                assert_eq!(error.exit_code(), code, "{error}");
                let message = error.to_string();
                assert!(message.contains(&file.display().to_string()), "{message}");
                let expected = format!("The destination already exists: {}.", file.display());
                match policy {
                    Policy::Csv { .. } => assert!(message.contains("--overwrite"), "{message}"),
                    Policy::New => assert_eq!(message, expected),
                }
                assert_eq!(fs::read(&target)?, b"another process");
                assert!(!message.contains(&temporary_name));
                assert_eq!(fs::read_dir(temp.path())?.count(), 1);
                fs::remove_file(&target)?;
            }
        }
        Ok(())
    }

    #[test]
    fn publication_rechecks_the_final_entry() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let file = temp.path().join("books.csv");
        for overwrite in [false, true] {
            let output = select(&file, overwrite)?;
            let staged = NamedTempFile::new_in(temp.path())?;
            fs::create_dir(&file)?;
            assert!(matches!(output.publish(staged), Err(CliError::Usage(_))));
            assert!(file.is_dir());
            assert_eq!(fs::read_dir(temp.path())?.count(), 1);
            fs::remove_dir(&file)?;
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn overwrite_rejects_late_links_and_sockets() -> io::Result<()> {
        use std::os::unix::{fs::symlink, net::UnixListener};
        let temp = tempfile::tempdir()?;
        let file = temp.path().join("books.csv");
        let target = temp.path().join("target");
        let output = select(&file, true)?;
        for dangling in [true, false] {
            if !dangling {
                fs::write(&target, b"prior")?;
            }
            let staged = NamedTempFile::new_in(temp.path())?;
            symlink(&target, &file)?;
            assert!(output.publish(staged).is_err());
            assert_eq!(fs::read_link(&file)?, target);
            fs::remove_file(&file)?;
        }
        let staged = NamedTempFile::new_in(temp.path())?;
        let _listener = UnixListener::bind(&file)?;
        let Err(error) = output.publish(staged) else {
            return Err(io::Error::other("a late socket must stop publication"));
        };
        assert_eq!(
            error.to_string(),
            format!(
                "The destination has an unsupported file type: {}.",
                file.display()
            )
        );
        let Err(error) = select(&file, true) else {
            return Err(io::Error::other("a socket must fail preflight"));
        };
        assert_eq!(
            error.to_string(),
            format!("Choose a regular file or directory: {}.", file.display())
        );
        assert_eq!(fs::read(target)?, b"prior");
        assert_eq!(fs::read_dir(temp.path())?.count(), 2);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn interrupt_during_staging_cleans_up() -> io::Result<()> {
        const CHILD_DIR: &str = "BITGARTH_TEST_INTERRUPT_DIR";
        if let Some(dir) = std::env::var_os(CHILD_DIR) {
            for (name, policy) in [
                ("books.csv", Policy::Csv { overwrite: true }),
                ("response.json", Policy::New),
            ] {
                let file = Path::new(&dir).join("./").join(name);
                let output = destination(Some(&file), || Ok(name.into()), policy)
                    .map_err(|error| io::Error::other(error.to_string()))?;
                for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
                    // SAFETY: only the isolated child changes its signal dispositions.
                    let ignore = || unsafe { libc::signal(signal, libc::SIG_IGN) };
                    assert_ne!(ignore(), libc::SIG_ERR);
                    let result = output.save(|staged| {
                        staged.write_all(b"partial plaintext")?;
                        // SAFETY: synchronously signal this test thread after writing.
                        assert_eq!(unsafe { libc::raise(signal) }, 0);
                        Ok(())
                    });
                    let Err(error) = result else {
                        return Err(io::Error::other("interrupt must stop publication"));
                    };
                    assert_eq!(error.exit_code(), 1);
                    assert_eq!(
                        error.to_string(),
                        format!("Cancelled while saving {}.", file.display())
                    );
                    assert_eq!(ignore(), libc::SIG_IGN);
                }
            }
            return Ok(());
        }

        let temp = tempfile::tempdir()?;
        let file = temp.path().join("books.csv");
        fs::write(&file, b"prior\xff")?;
        let child = std::process::Command::new(std::env::current_exe()?)
            .arg("interrupt_during_staging_cleans_up")
            .env(CHILD_DIR, temp.path())
            .output()?;
        assert_eq!(fs::read(&file)?, b"prior\xff");
        assert_eq!(fs::read_dir(temp.path())?.count(), 1);
        assert!(child.status.success(), "{child:?}");
        Ok(())
    }

    #[test]
    fn failed_replacement_keeps_the_previous_file() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let file = temp.path().join("books.csv");
        fs::write(&file, b"prior")?;
        let output = select(&file, true)?;
        let staged = NamedTempFile::new_in(temp.path())?;
        // Force persist itself to fail after the destination passes inspection.
        fs::remove_file(staged.path())?;
        let temporary_name = staged.path().to_string_lossy().into_owned();
        let Err(error) = output.publish(staged) else {
            return Err(io::Error::other("the staging file is gone"));
        };
        assert_eq!(error.exit_code(), 1);
        let message = error.to_string();
        assert!(message.contains(&file.display().to_string()), "{message}");
        assert!(!message.contains(&temporary_name), "{message}");
        assert_eq!(fs::read(&file)?, b"prior");
        assert_eq!(fs::read_dir(temp.path())?.count(), 1);
        Ok(())
    }
}
