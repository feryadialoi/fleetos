use std::path::{Path, PathBuf};

/// Where FleetOS keeps its socket, database, lock and log. `$FLEETOS_HOME`, else `~/.fleetos`.
#[derive(Debug, Clone)]
pub struct Paths {
    pub home: PathBuf,
}

impl Paths {
    pub fn new(home: impl Into<PathBuf>) -> Self {
        Paths { home: home.into() }
    }

    pub fn from_env() -> std::io::Result<Self> {
        if let Some(h) = std::env::var_os("FLEETOS_HOME").filter(|h| !h.is_empty()) {
            return Ok(Paths::new(h));
        }
        let home = std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .ok_or_else(|| std::io::Error::other("neither FLEETOS_HOME nor HOME is set"))?;
        Ok(Paths::new(Path::new(&home).join(".fleetos")))
    }

    pub fn socket(&self) -> PathBuf {
        self.home.join("fleetosd.sock")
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

    /// There while this computer is standalone; holds the port of its console page.
    pub fn standalone(&self) -> PathBuf {
        self.home.join("standalone")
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
