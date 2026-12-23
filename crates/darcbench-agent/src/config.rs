//! Agent configuration, state directory and access tokens.

use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Component, Path, PathBuf};

/// Default port. Chosen high and unusual so it is unlikely to collide with
/// anything already running on a hosting server, and never 80/443, which
/// DARCBench must never take over.
pub(crate) const DEFAULT_PORT: u16 = 7842;

/// Identifies a directory that DARCBench created and may remove on request.
///
/// Uninstall must never infer ownership merely from a user-supplied `--home`
/// path. The marker is deliberately paired with `agent.key` validation below;
/// neither file alone is sufficient evidence that a directory is agent state.
pub(crate) const STATE_MARKER: &str = ".darcbench-state-v1";
const STATE_MARKER_CONTENT: &[u8] = b"DARCBench managed state directory\nversion=1\n";

/// Ports the agent refuses to bind, no matter what is requested.
///
/// Binding these on a live hosting server would either fail or, worse,
/// succeed after something else died and quietly replace a customer's web
/// server. See `docs/INSTALLER-AND-DISCOVERY.md`.
pub(crate) const FORBIDDEN_PORTS: &[u16] = &[80, 443, 22, 21, 25, 3306, 5432, 6379, 8443];

#[derive(Debug, Clone)]
pub(crate) struct AgentConfig {
    pub(crate) bind: SocketAddr,
    pub(crate) state_dir: PathBuf,
    /// Only a freshly generated bearer may appear in a bootstrap URL.
    pub(crate) bootstrap: Option<AccessToken>,
    /// When true, the agent was explicitly asked to listen on a non-loopback
    /// address. This raises additional warnings and is never the default.
    pub(crate) non_loopback_requested: bool,
}

impl AgentConfig {
    pub(crate) fn is_loopback(&self) -> bool {
        self.bind.ip().is_loopback()
    }

    /// Include a fragment only when the operator needs a new credential.
    pub(crate) fn dashboard_url(&self) -> String {
        let host = match self.bind.ip() {
            IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
            ip => ip,
        };
        let mut url = format!("http://{}/", SocketAddr::new(host, self.bind.port()));
        if let Some(token) = &self.bootstrap {
            url.push_str("#token=");
            url.push_str(
                &percent_encoding::utf8_percent_encode(
                    token.expose(),
                    percent_encoding::NON_ALPHANUMERIC,
                )
                .to_string(),
            );
        }
        url
    }
}

/// A high-entropy bearer token.
///
/// Deliberately a distinct type with no `Display`, so it cannot be logged by
/// accident; revealing it requires calling [`AccessToken::expose`].
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct AccessToken(String);

impl AccessToken {
    /// Generates a 256-bit token from the OS CSPRNG.
    pub(crate) fn generate() -> Result<Self, std::io::Error> {
        let mut raw = [0u8; 32];
        getrandom::getrandom(&mut raw)
            .map_err(|e| std::io::Error::other(format!("entropy unavailable: {e}")))?;
        Ok(Self(hex::encode(raw)))
    }

    pub(crate) fn configured(value: String) -> std::io::Result<Self> {
        // The HTTP reader accepts a textual header and trims the bearer.
        // Reject an unusable secret without quoting it in a diagnostic.
        if value.len() < 32
            || value.trim() != value
            || !value.bytes().all(|b| b.is_ascii_graphic() || b == b' ')
        {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput,
                "a fixed dashboard token requires at least 32 printable ASCII bytes without surrounding whitespace"));
        }
        Ok(Self(value))
    }

    /// Validate the opened descriptor before reading any credential bytes.
    pub(crate) fn read_file(path: &Path) -> std::io::Result<Self> {
        use rustix::fs::{open, Mode, OFlags};
        use std::io::{Error, ErrorKind, Read};
        use std::os::unix::fs::MetadataExt;

        const LIMIT: usize = 4096;
        let flags =
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC | OFlags::NOCTTY;
        let file = std::fs::File::from(open(path, flags, Mode::empty())?);
        let metadata = file.metadata()?;
        if !metadata.is_file()
            || metadata.uid() != rustix::process::geteuid().as_raw()
            || metadata.nlink() != 1
            || metadata.mode() & 0o077 != 0
        {
            return Err(Error::new(
                ErrorKind::PermissionDenied,
                "the token file must be private, owned by this user and have exactly one link",
            ));
        }
        // Allow one optional line ending. Limit the actual read even if
        // the file grows between the metadata check and the read.
        let mut value = String::new();
        file.take(LIMIT as u64 + 3).read_to_string(&mut value)?;
        if value.ends_with('\n') {
            value.pop();
            if value.ends_with('\r') {
                value.pop();
            }
        }
        if value.len() > LIMIT {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "the file token exceeds 4096 bytes",
            ));
        }
        Self::configured(value)
    }

    pub(crate) fn expose(&self) -> &str {
        &self.0
    }

    /// Constant-time comparison.
    ///
    /// A short-circuiting `==` on a secret is a timing oracle. The dashboard is
    /// reachable over a network in tunnelled setups, so this matters.
    pub(crate) fn matches(&self, candidate: &str) -> bool {
        let expected = self.0.as_bytes();
        let actual = candidate.as_bytes();
        // Length is observable. Compare all bytes for equal-length inputs.
        if expected.len() != actual.len() {
            return false;
        }
        let mut diff = 0u8;
        for (a, b) in expected.iter().zip(actual) {
            diff |= a ^ b;
        }
        diff == 0
    }
}

impl std::fmt::Debug for AccessToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AccessToken([redacted])")
    }
}

/// Resolves the state directory.
///
/// Order: `DARCBENCH_HOME`, then `$XDG_STATE_HOME/darcbench`, then
/// `$HOME/.local/state/darcbench`, then `/var/lib/darcbench` for a system
/// service. All callers that write state check directory ownership and
/// permissions, including for explicit locations.
pub(crate) fn default_state_dir() -> PathBuf {
    let path = |key: &str| std::env::var_os(key).map(PathBuf::from);
    select_state_dir(path("DARCBENCH_HOME"), path("XDG_STATE_HOME"), path("HOME"))
}

fn select_state_dir(
    explicit: Option<PathBuf>,
    xdg: Option<PathBuf>,
    home: Option<PathBuf>,
) -> PathBuf {
    explicit
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| xdg.filter(|p| p.is_absolute()).map(|p| p.join("darcbench")))
        .or_else(|| {
            home.filter(|p| p.is_absolute() && p != Path::new("/"))
                .map(|p| p.join(".local/state/darcbench"))
        })
        .unwrap_or_else(|| PathBuf::from("/var/lib/darcbench"))
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum StateDirError {
    #[error("state directory must be an absolute, normalized path: {0}")]
    UnsafePath(PathBuf),
    #[error("state directory is too broad to manage safely: {0}")]
    BroadPath(PathBuf),
    #[error("state directory resolves through a symlink: {0}")]
    SymlinkedPath(PathBuf),
    #[error("state directory appears to be a source repository: {0}")]
    SourceRepository(PathBuf),
    #[error("state must be owned by this user and protected against writes by other users: {0}")]
    Untrusted(PathBuf),
    #[error("unexpected entry in agent state, use a dedicated directory: {0}")]
    Unexpected(PathBuf),
    #[error("state directory is not marked as DARCBench-managed: {0}")]
    Unmanaged(PathBuf),
    #[error("state directory metadata could not be inspected: {0}")]
    Io(#[from] std::io::Error),
}

/// Records that a successfully opened agent state directory is DARCBench-managed.
///
/// Callers create or validate `agent.key` first. This permits safe migration of
/// pre-marker installations without blessing an arbitrary empty directory.
pub(crate) fn mark_state_dir(state_dir: &Path) -> Result<(), StateDirError> {
    validate_state_path(state_dir, false)?;
    validate_regular_file(&state_dir.join("agent.key"))?;

    let marker = state_dir.join(STATE_MARKER);
    match new_private_file(&marker) {
        Ok(mut file) => {
            file.write_all(STATE_MARKER_CONTENT)?;
            file.sync_all()?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            if !marker_is_complete(&marker)? {
                // A crash or a full disk stopped the write above. Finish it.
                // Another command doing the same writes the same bytes.
                let mut file = std::fs::OpenOptions::new().write(true).open(&marker)?;
                file.write_all(STATE_MARKER_CONTENT)?;
                file.sync_all()?;
                validate_marker(&marker)?;
            }
        }
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

/// Validates the identity of the state root. Deletion also requires a complete
/// inventory of the individual artifacts to remove.
pub(crate) fn validate_uninstall_target(state_dir: &Path) -> Result<(), StateDirError> {
    validate_state_path(state_dir, true)?;
    validate_regular_file(&state_dir.join("agent.key"))?;
    validate_marker(&state_dir.join(STATE_MARKER))
}

/// Validates a state root before any key or database is created inside it.
pub(crate) fn validate_state_dir_location(state_dir: &Path) -> Result<(), StateDirError> {
    validate_state_path(state_dir, false)?;
    validate_layout(state_dir)
}

/// Preview the same path policy as preparation, without creating even a
/// missing parent. Admission is provisional. Creation, locking and scratch
/// allocation each recheck the directory that they will actually use.
pub(crate) fn planned_state_dir(state_dir: &Path) -> Result<&Path, StateDirError> {
    validate_shape(state_dir, false)?;
    for path in state_dir.ancestors().collect::<Vec<_>>().into_iter().rev() {
        match validate_directory(path, path == state_dir) {
            Ok(()) => {}
            Err(StateDirError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                let parent = path.parent().ok_or(StateDirError::Io(e))?;
                check_directory_access(parent)?;
                return Ok(state_dir);
            }
            Err(error) => return Err(error),
        }
    }
    reject_repository(state_dir)?;
    validate_layout(state_dir)?;
    check_directory_access(state_dir)?;
    let key = state_dir.join("agent.key");
    if key.try_exists()? && !key_is_unwritten(state_dir)? {
        darcbench_report::AgentKey::check_file(&key).map_err(|_| StateDirError::Untrusted(key))?;
    }
    for name in ["runs", "scratch"] {
        let path = state_dir.join(name);
        if path.try_exists()? {
            check_directory_access(&path)?;
        }
    }
    Ok(state_dir)
}

fn check_directory_access(path: &Path) -> Result<(), StateDirError> {
    use rustix::fs::{accessat, Access, AtFlags, CWD};
    accessat(
        CWD,
        path,
        Access::WRITE_OK | Access::EXEC_OK,
        AtFlags::EACCESS,
    )
    .map_err(std::io::Error::from)?;
    Ok(())
}

/// Create missing components privately, after validating every existing parent.
/// Calling create_dir_all first would follow a link before we could reject it.
pub(crate) fn prepare_state_dir(state_dir: &Path) -> std::io::Result<()> {
    let invalid = |error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error);
    validate_shape(state_dir, false).map_err(invalid)?;
    for path in state_dir.ancestors().collect::<Vec<_>>().into_iter().rev() {
        match create_private_directory(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        validate_directory(path, path == state_dir).map_err(invalid)?;
    }
    validate_state_dir_location(state_dir).map_err(invalid)?;
    // The shared lock is held while a key is written, so taking this one
    // proves that an empty key was abandoned and is not about to be written.
    if key_is_unwritten(state_dir)? {
        if let Ok(_guard) = crate::artifacts::state_lock(state_dir, true) {
            if key_is_unwritten(state_dir)? {
                std::fs::remove_file(state_dir.join("agent.key"))?;
            }
        }
    }
    Ok(())
}

/// Whether a crash or a full disk stopped the creation of the signing key,
/// leaving an empty file that would fail every later command.
///
/// The marker and the history come after a whole key. Beside either of them an
/// empty key is damage to an identity in use, which nothing here may replace.
fn key_is_unwritten(state_dir: &Path) -> std::io::Result<bool> {
    for later in [STATE_MARKER, "index.db", "runs"] {
        if state_dir.join(later).try_exists()? {
            return Ok(false);
        }
    }
    match std::fs::symlink_metadata(state_dir.join("agent.key")) {
        Ok(key) => Ok(key.is_file() && key.len() == 0),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn validate_shape(state_dir: &Path, for_removal: bool) -> Result<(), StateDirError> {
    if !state_dir.is_absolute()
        || state_dir
            .components()
            .any(|component| matches!(component, Component::CurDir | Component::ParentDir))
    {
        return Err(StateDirError::UnsafePath(state_dir.to_path_buf()));
    }

    let depth = state_dir
        .components()
        .filter(|component| matches!(component, Component::Normal(_)))
        .count();
    let sensitive_root = std::env::var_os("HOME").is_some_and(|home| state_dir == Path::new(&home))
        || std::env::current_dir().is_ok_and(|cwd| state_dir == cwd);
    if depth < if for_removal { 3 } else { 2 } || sensitive_root {
        return Err(StateDirError::BroadPath(state_dir.to_path_buf()));
    }
    Ok(())
}

fn validate_state_path(state_dir: &Path, for_removal: bool) -> Result<(), StateDirError> {
    validate_shape(state_dir, for_removal)?;
    for path in state_dir.ancestors().collect::<Vec<_>>().into_iter().rev() {
        validate_directory(path, path == state_dir)?;
    }
    reject_repository(state_dir)
}

fn reject_repository(state_dir: &Path) -> Result<(), StateDirError> {
    if state_dir.join(".git").try_exists()? {
        return Err(StateDirError::SourceRepository(state_dir.to_path_buf()));
    }
    Ok(())
}

pub(crate) fn validate_directory(path: &Path, owned: bool) -> Result<(), StateDirError> {
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.is_symlink() {
        return Err(StateDirError::SymlinkedPath(path.to_path_buf()));
    }
    if !metadata.is_dir() {
        return Err(StateDirError::UnsafePath(path.to_path_buf()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let root = metadata.uid() == 0;
        let ours = metadata.uid() == rustix::process::geteuid().as_raw();
        // A root-owned sticky ancestor such as /tmp protects each user's entries.
        let sticky_parent = !owned && root && metadata.mode() & 0o1000 != 0;
        if (!ours && (owned || !root)) || (metadata.mode() & 0o022 != 0 && !sticky_parent) {
            return Err(StateDirError::Untrusted(path.to_path_buf()));
        }
    }
    Ok(())
}

fn validate_layout(state_dir: &Path) -> Result<(), StateDirError> {
    // Proxy and external-session commands can precede the first run. They
    // never create history, scratch, or SQLite files. Do not adopt any of
    // those names from an unrelated directory by generating a fresh key.
    let has_key = state_dir.join("agent.key").try_exists()?;
    let has_index = state_dir.join("index.db").try_exists()?;
    for entry in std::fs::read_dir(state_dir)? {
        let entry = entry?;
        let path = entry.path();
        match entry.file_name().to_str() {
            Some("external") => validate_directory(&path, true)?,
            Some("runs" | "scratch") if has_key => validate_directory(&path, true)?,
            // `mark_state_dir` completes an interrupted marker. Rejecting it
            // here would keep every command from ever getting that far.
            Some(STATE_MARKER) if has_key => {
                marker_is_complete(&path)?;
            }
            Some("agent.key" | "proxy.json") => validate_regular_file(&path)?,
            Some("index.db") if has_key => validate_regular_file(&path)?,
            // SQLite creates and removes these while other commands run. The
            // index can appear, and its side files vanish, during this scan.
            Some("index.db-wal" | "index.db-shm" | "index.db-journal")
                if has_key && (has_index || state_dir.join("index.db").try_exists()?) =>
            {
                match std::fs::symlink_metadata(&path) {
                    // Looked up just before its last name was removed.
                    #[cfg(unix)]
                    Ok(metadata) if std::os::unix::fs::MetadataExt::nlink(&metadata) == 0 => {}
                    Ok(metadata) => check_regular_file(&path, &metadata)?,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
            _ => return Err(StateDirError::Unexpected(path)),
        }
    }
    Ok(())
}

pub(crate) fn new_private_file(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.write(true).create_new(true).open(path)
}

pub(crate) fn create_private_directory(path: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

pub(crate) fn ensure_private_directory(path: &Path) -> std::io::Result<()> {
    match create_private_directory(path) {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            validate_directory(path, true).map_err(std::io::Error::other)
        }
        result => result,
    }
}

pub(crate) fn validate_regular_file(path: &Path) -> Result<(), StateDirError> {
    regular_file_metadata(path).map(|_| ())
}

pub(crate) fn regular_file_metadata(path: &Path) -> Result<std::fs::Metadata, StateDirError> {
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|_| StateDirError::Unmanaged(path.to_path_buf()))?;
    check_regular_file(path, &metadata)?;
    Ok(metadata)
}

fn check_regular_file(path: &Path, metadata: &std::fs::Metadata) -> Result<(), StateDirError> {
    if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
        return Err(StateDirError::Unmanaged(path.to_path_buf()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.uid() != rustix::process::geteuid().as_raw()
            || metadata.nlink() != 1
            || metadata.mode() & 0o022 != 0
        {
            return Err(StateDirError::Untrusted(path.to_path_buf()));
        }
    }
    Ok(())
}

fn validate_marker(marker: &Path) -> Result<(), StateDirError> {
    if marker_is_complete(marker)? {
        return Ok(());
    }
    Err(StateDirError::Unmanaged(marker.to_path_buf()))
}

/// False for a marker whose write was cut short. Any other content belongs to
/// something else and is an error.
fn marker_is_complete(marker: &Path) -> Result<bool, StateDirError> {
    let length = regular_file_metadata(marker)?.len();
    if length <= STATE_MARKER_CONTENT.len() as u64 {
        let content = std::fs::read(marker)?;
        if STATE_MARKER_CONTENT.starts_with(&content) {
            return Ok(content.len() == STATE_MARKER_CONTENT.len());
        }
    }
    Err(StateDirError::Unmanaged(marker.to_path_buf()))
}

/// A validated, absolute path inside the state directory.
///
/// Every filesystem write the agent performs goes through this type. The
/// component grammar is restrictive enough that traversal is impossible, and
/// the result is asserted to still be under the root.
#[derive(Debug, Clone)]
pub(crate) struct StatePath(PathBuf);

#[derive(Debug, thiserror::Error)]
pub(crate) enum PathError {
    #[error("path component `{0}` is not permitted")]
    IllegalComponent(String),
    #[error("resolved path escapes the state directory")]
    Escape,
}

impl StatePath {
    /// Joins `components` under `root`, rejecting anything that could escape.
    pub(crate) fn join(root: &std::path::Path, components: &[&str]) -> Result<Self, PathError> {
        let mut path = root.to_path_buf();
        for component in components {
            if component.is_empty()
                || component == &"."
                || component == &".."
                || component.contains('/')
                || component.contains('\\')
                || component.contains('\0')
            {
                return Err(PathError::IllegalComponent((*component).to_string()));
            }
            path.push(component);
        }
        if !path.starts_with(root) {
            return Err(PathError::Escape);
        }
        Ok(Self(path))
    }

    pub(crate) fn as_path(&self) -> &std::path::Path {
        &self.0
    }
}

/// Validates a requested bind port.
pub(crate) fn validate_port(port: u16) -> Result<u16, String> {
    if port == 0 {
        return Err("port 0 would bind an arbitrary ephemeral port".to_string());
    }
    if FORBIDDEN_PORTS.contains(&port) {
        return Err(format!(
            "port {port} is reserved for existing services; DARCBench never binds it. \
             Pick another port with --port."
        ));
    }
    if port < 1024 {
        return Err(format!(
            "port {port} is privileged; DARCBench does not bind privileged ports"
        ));
    }
    Ok(port)
}

#[cfg(test)]
// In tests, `unwrap`/`expect` panicking *is* the failure signal.
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic_in_result_fn)]
mod tests {
    use super::*;

    fn temporary_state_dir(label: &str) -> PathBuf {
        let token = AccessToken::generate().expect("test token");
        let path = std::env::temp_dir()
            .join("darcbench-state-tests")
            .join(format!(
                "{label}-{}-{}",
                std::process::id(),
                &token.expose()[..12]
            ));
        prepare_state_dir(&path).expect("create test state directory");
        path.canonicalize().expect("canonical test state directory")
    }

    #[test]
    fn planning_state_validates_existing_parents_without_creating_missing_children() {
        let root = temporary_state_dir("preview");
        let path = root.join("missing/state");
        assert_eq!(planned_state_dir(&path).unwrap(), path);
        assert!(!root.join("missing").exists());
        assert!(matches!(
            planned_state_dir(&std::env::current_dir().unwrap()),
            Err(StateDirError::BroadPath(_))
        ));
        assert!(planned_state_dir(std::path::Path::new("relative")).is_err());
        let other = root.join("other");
        std::fs::write(&other, "unrelated").unwrap();
        assert!(matches!(
            planned_state_dir(&root),
            Err(StateDirError::Unexpected(_))
        ));
        assert!(planned_state_dir(&other.join("state")).is_err());
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "unrelated");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn planning_state_rejects_dangling_links_and_writable_ancestors() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let root = temporary_state_dir("preview-links");
        let link = root.join("link");
        symlink(root.join("absent"), &link).unwrap();
        assert!(matches!(
            planned_state_dir(&link.join("state")),
            Err(StateDirError::SymlinkedPath(_))
        ));
        assert!(!root.join("absent").exists());
        let shared = root.join("shared");
        create_private_directory(&shared).unwrap();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o770)).unwrap();
        assert!(matches!(
            planned_state_dir(&shared.join("state")),
            Err(StateDirError::Untrusted(_))
        ));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn planning_checks_the_key_without_creating_or_replacing_it() {
        let root = temporary_state_dir("preview-key");
        let key = root.join("agent.key");
        assert!(planned_state_dir(&root).is_ok());
        assert!(!key.exists());
        new_private_file(&key).unwrap().write_all(&[1; 31]).unwrap();
        assert!(planned_state_dir(&root).is_err());
        assert_eq!(std::fs::read(&key).unwrap(), [1; 31]);
        std::fs::write(&key, [2; 32]).unwrap();
        assert!(planned_state_dir(&root).is_ok());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(planned_state_dir(&root).is_err());
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn tokens_are_high_entropy_and_unique() {
        let a = AccessToken::generate().expect("token");
        let b = AccessToken::generate().expect("token");
        assert_eq!(a.expose().len(), 64, "256 bits as hex");
        assert_ne!(a.expose(), b.expose());
    }

    #[test]
    fn token_comparison_accepts_only_the_exact_value() {
        let token = AccessToken::generate().expect("token");
        assert!(token.matches(token.expose()));
        assert!(!token.matches(""));
        assert!(!token.matches("short"));
        assert!(!token.matches(&format!("{}x", token.expose())));
        let mut wrong = token.expose().to_string();
        wrong.replace_range(0..1, if wrong.starts_with('a') { "b" } else { "a" });
        assert!(!token.matches(&wrong));
    }

    #[test]
    fn token_is_never_rendered_by_debug() {
        let token = AccessToken::generate().expect("token");
        let rendered = format!("{token:?}");
        assert!(!rendered.contains(token.expose()));
        assert!(rendered.contains("redacted"));
    }

    #[test]
    fn uninstall_requires_agent_key_and_valid_marker() {
        let state = temporary_state_dir("managed");
        assert!(matches!(
            validate_uninstall_target(&state),
            Err(StateDirError::Unmanaged(_))
        ));

        darcbench_report::AgentKey::load_or_create(&state.join("agent.key")).expect("key");
        mark_state_dir(&state).expect("mark state");
        validate_uninstall_target(&state).expect("validate managed state");

        std::fs::write(state.join(STATE_MARKER), b"forged marker").expect("corrupt marker");
        assert!(matches!(
            validate_uninstall_target(&state),
            Err(StateDirError::Unmanaged(_))
        ));
        assert!(mark_state_dir(&state).is_err());
        assert!(validate_state_dir_location(&state).is_err());
        std::fs::remove_dir_all(&state).expect("remove isolated test state");
    }

    #[test]
    fn an_empty_key_is_replaced_only_before_it_was_ever_used() {
        let state = temporary_state_dir("empty-key");
        let key = state.join("agent.key");
        new_private_file(&key).unwrap();
        planned_state_dir(&state).expect("an empty key blocked the preview");
        assert!(key.exists(), "a preview changes nothing");
        // Another command may be about to write the key.
        let writer = crate::artifacts::state_lock(&state, false).unwrap();
        prepare_state_dir(&state).unwrap();
        assert!(key.exists(), "removed a key somebody was writing");
        drop(writer);
        prepare_state_dir(&state).unwrap();
        darcbench_report::AgentKey::load_or_create(&key).expect("a new key");
        let whole = std::fs::read(&key).unwrap();
        prepare_state_dir(&state).unwrap();
        assert_eq!(std::fs::read(&key).unwrap(), whole);

        mark_state_dir(&state).unwrap();
        std::fs::File::create(&key).unwrap();
        prepare_state_dir(&state).unwrap();
        assert!(key.exists(), "replaced the damaged key of an agent in use");
        assert!(planned_state_dir(&state).is_err());
        std::fs::remove_dir_all(&state).expect("remove isolated test state");
    }

    #[test]
    fn a_marker_cut_short_by_a_crash_is_completed_by_the_next_command() {
        let state = temporary_state_dir("cut-short");
        darcbench_report::AgentKey::load_or_create(&state.join("agent.key")).expect("key");
        let marker = state.join(STATE_MARKER);
        for written in [0, 1, STATE_MARKER_CONTENT.len() - 1] {
            let _ = std::fs::remove_file(&marker);
            new_private_file(&marker)
                .and_then(|mut file| file.write_all(&STATE_MARKER_CONTENT[..written]))
                .expect("partial marker");
            // Deleting still needs the whole marker, everything else may go on.
            assert!(validate_uninstall_target(&state).is_err());
            validate_state_dir_location(&state).expect("a partial marker blocked every command");
            mark_state_dir(&state).expect("complete the marker");
            validate_uninstall_target(&state).expect("the marker is whole again");
        }
        std::fs::remove_dir_all(&state).expect("remove isolated test state");
    }

    #[test]
    fn a_state_scan_tolerates_sqlite_files_that_come_and_go() {
        let state = temporary_state_dir("sqlite");
        darcbench_report::AgentKey::load_or_create(&state.join("agent.key")).expect("key");
        let journal = state.join("index.db-journal");
        // Without an index the name belongs to something else.
        new_private_file(&journal).expect("journal");
        assert!(validate_state_dir_location(&state).is_err());
        new_private_file(&state.join("index.db")).expect("index");

        let stop = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let _ = std::fs::remove_file(&journal);
                    let _ = new_private_file(&journal);
                }
            });
            let result = (0..5_000).try_for_each(|_| validate_state_dir_location(&state));
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
            result.expect("a vanished journal was reported as an unsafe directory");
        });

        let _ = std::fs::remove_file(&journal);
        std::os::unix::fs::symlink(state.join("nowhere"), &journal).expect("dangling link");
        assert!(validate_state_dir_location(&state).is_err());
        std::fs::remove_dir_all(&state).expect("remove isolated test state");
    }

    #[test]
    fn uninstall_rejects_broad_and_source_repository_paths() {
        for broad in [
            Path::new("/"),
            Path::new("/home"),
            Path::new("/home/example"),
        ] {
            assert!(matches!(
                validate_uninstall_target(broad),
                Err(StateDirError::BroadPath(_))
            ));
        }

        let state = temporary_state_dir("repository");
        std::fs::create_dir(state.join(".git")).expect("create repository sentinel");
        std::fs::write(state.join("agent.key"), b"test key").expect("write key sentinel");
        assert!(matches!(
            mark_state_dir(&state),
            Err(StateDirError::SourceRepository(_))
        ));
        std::fs::remove_dir_all(&state).expect("remove isolated test state");
    }

    #[cfg(unix)]
    #[test]
    fn uninstall_rejects_a_symlinked_state_directory() {
        let real = temporary_state_dir("real");
        darcbench_report::AgentKey::load_or_create(&real.join("agent.key")).expect("key");
        mark_state_dir(&real).expect("mark real state");

        let link_parent = temporary_state_dir("link-parent");
        let link = link_parent.join("state-link");
        std::os::unix::fs::symlink(&real, &link).expect("create state symlink");
        assert!(matches!(
            validate_uninstall_target(&link),
            Err(StateDirError::SymlinkedPath(_))
        ));

        std::fs::remove_file(&link).expect("remove test symlink");
        std::fs::remove_dir_all(&link_parent).expect("remove test link parent");
        std::fs::remove_dir_all(&real).expect("remove isolated test state");
    }

    #[test]
    fn reserved_and_privileged_ports_are_refused() {
        for port in [80, 443, 22, 3306, 5432, 6379] {
            assert!(validate_port(port).is_err(), "port {port} must be refused");
        }
        assert!(validate_port(0).is_err());
        assert!(validate_port(1023).is_err());
        assert_eq!(validate_port(DEFAULT_PORT).expect("default"), DEFAULT_PORT);
        assert_eq!(validate_port(9000).expect("ok"), 9000);
    }

    #[test]
    fn state_paths_cannot_traverse_out_of_the_root() {
        let root = std::path::Path::new("/var/lib/darcbench");
        assert!(StatePath::join(root, &["runs", "run_abc"]).is_ok());
        for evil in ["..", ".", "", "../etc", "a/b", "a\\b", "nul\0byte"] {
            assert!(
                StatePath::join(root, &["runs", evil]).is_err(),
                "component `{evil}` must be rejected"
            );
        }
    }

    #[test]
    fn state_path_stays_under_the_root() {
        let root = std::path::Path::new("/var/lib/darcbench");
        let path = StatePath::join(root, &["runs", "run_1", "bundle.json"]).expect("join");
        assert!(path.as_path().starts_with(root));
        assert_eq!(
            path.as_path(),
            std::path::Path::new("/var/lib/darcbench/runs/run_1/bundle.json")
        );
    }

    #[test]
    fn dashboard_url_carries_the_token_and_a_reachable_host() {
        let config = AgentConfig {
            bind: SocketAddr::from(([127, 0, 0, 1], DEFAULT_PORT)),
            state_dir: PathBuf::from("/tmp/darcbench"),
            bootstrap: Some(AccessToken("deadbeef".into())),
            non_loopback_requested: false,
        };
        assert_eq!(
            config.dashboard_url(),
            "http://127.0.0.1:7842/#token=deadbeef"
        );
        assert!(config.is_loopback());

        // 0.0.0.0 is not a URL a browser can use; it must be rendered as
        // localhost rather than handed to the operator verbatim.
        let wildcard = AgentConfig {
            bind: SocketAddr::from(([0, 0, 0, 0], 9000)),
            ..config
        };
        assert!(wildcard
            .dashboard_url()
            .starts_with("http://127.0.0.1:9000/"));
        let supervised = AgentConfig {
            bind: SocketAddr::from(([0_u16; 8], 9000)),
            bootstrap: None,
            ..wildcard
        };
        assert_eq!(supervised.dashboard_url(), "http://[::1]:9000/");
    }

    #[test]
    fn a_file_bearer_requires_one_private_regular_file_and_one_complete_value() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let root = temporary_state_dir("credentials");
        let path = root.join("key");
        let alias = root.join("alias");
        let secret = "7".repeat(64);
        new_private_file(&path).unwrap();
        for suffix in ["", "\n", "\r\n"] {
            std::fs::write(&path, format!("{secret}{suffix}")).unwrap();
            assert!(AccessToken::read_file(&path).unwrap().matches(&secret));
        }
        for bad in [
            String::new(),
            format!("{secret}\n{secret}"),
            format!("{secret}\n\n"),
            "x".repeat(4097),
        ] {
            std::fs::write(&path, bad).unwrap();
            assert!(AccessToken::read_file(&path).is_err());
        }
        let full = "b".repeat(4096);
        std::fs::write(&path, format!("{full}\r\n")).unwrap();
        assert!(AccessToken::read_file(&path).unwrap().matches(&full));
        symlink(&path, &alias).unwrap();
        assert!(AccessToken::read_file(&alias).is_err());
        std::fs::remove_file(&alias).unwrap();
        std::fs::hard_link(&path, &alias).unwrap();
        assert!(AccessToken::read_file(&path).is_err());
        std::fs::remove_file(alias).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert!(AccessToken::read_file(&path).is_err());
        assert!(AccessToken::read_file(&root).is_err());
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn fixed_tokens_must_survive_bearer_parsing_and_stay_out_of_errors() {
        let secret = "s".repeat(32);
        assert!(AccessToken::configured(secret.clone())
            .unwrap()
            .matches(&secret));
        for invalid in [
            "x".repeat(31),
            format!(" {secret}"),
            format!("{secret} "),
            format!("{secret}\n"),
            format!("{secret}é"),
            format!("{secret}\rx"),
        ] {
            let error = AccessToken::configured(invalid.clone()).unwrap_err();
            assert!(!error.to_string().contains(&invalid));
            assert!(!error.to_string().contains(&secret));
        }
    }

    #[test]
    fn state_dir_prefers_the_explicit_override() {
        let home = || Some(PathBuf::from("/home/test"));
        let xdg = || Some(PathBuf::from("/var/state"));
        let explicit = PathBuf::from("/tmp/private/agent");
        assert_eq!(
            select_state_dir(Some(explicit.clone()), xdg(), home()),
            explicit
        );
        assert_eq!(
            select_state_dir(Some(PathBuf::new()), xdg(), home()),
            Path::new("/var/state/darcbench")
        );
        assert_eq!(
            select_state_dir(None, Some("relative".into()), home()),
            Path::new("/home/test/.local/state/darcbench")
        );
        for fallback in [
            None,
            Some("/".into()),
            Some("".into()),
            Some("relative".into()),
        ] {
            let dir = select_state_dir(None, None, fallback);
            assert!(dir.is_absolute() && !dir.starts_with("/tmp"));
            assert_eq!(dir, Path::new("/var/lib/darcbench"));
        }
    }
}
