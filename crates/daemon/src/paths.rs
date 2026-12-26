use std::path::{Path, PathBuf};

/// Where FleetOS keeps its socket, database, lock and log. `$FLEETOS_HOME`, else `~/.fleetos`.
#[derive(Debug, Clone)]
pub struct Paths {
    pub home: PathBuf,
    /// The socket a night worker has instead of the daemon's (specs/night-shift.md).
    door: Option<PathBuf>,
}

impl Paths {
    pub fn new(home: impl Into<PathBuf>) -> Self {
        Paths { home: home.into(), door: None }
    }

    /// As [`Paths::home_from_env`], with the socket `$FLEETOS_SOCKET` if it is that home's: a
    /// test's daemon in a night worker's shell has its own.
    pub fn from_env() -> std::io::Result<Self> {
        let mut paths = Self::home_from_env()?;
        let door = std::env::var_os("FLEETOS_SOCKET").map(PathBuf::from);
        paths.door = door.filter(|d| d.starts_with(&paths.home));
        Ok(paths)
    }

    fn home_from_env() -> std::io::Result<Self> {
        if let Some(h) = std::env::var_os("FLEETOS_HOME").filter(|h| !h.is_empty()) {
            return Ok(Paths::new(h));
        }
        let home = std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .ok_or_else(|| std::io::Error::other("neither FLEETOS_HOME nor HOME is set"))?;
        Ok(Paths::new(Path::new(&home).join(".fleetos")))
    }

    pub fn socket(&self) -> PathBuf {
        self.door.clone().unwrap_or_else(|| self.home.join("fleetosd.sock"))
    }

    /// The socket of one night worker: short, for a socket's path may have about 100 bytes.
    pub fn door(&self, n: u64) -> PathBuf {
        self.home.join("s").join(n.to_string())
    }

    pub fn db(&self) -> PathBuf {
        self.home.join("fleetos.db")
    }

    pub fn lock(&self) -> PathBuf {
        self.home.join("fleetosd.lock")
    }

    pub fn config(&self) -> PathBuf {
        self.home.join("config.toml")
    }

    /// This daemon's mesh certificate and key.
    pub fn mesh(&self) -> PathBuf {
        self.home.join("mesh")
    }

    /// The MCP servers of the user's that a worker keeps, one file per worker.
    pub fn worker_mcp(&self, worker: &str) -> PathBuf {
        self.home.join("worker-mcp").join(format!("{worker}.json"))
    }

    pub fn log(&self) -> PathBuf {
        self.home.join("fleetosd.log")
    }

    /// Create the home dir with mode 0700.
    pub fn ensure_home(&self) -> std::io::Result<()> {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.home)?;
        std::fs::set_permissions(&self.home, std::fs::Permissions::from_mode(0o700))
    }
}
