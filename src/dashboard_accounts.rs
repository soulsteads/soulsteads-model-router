//! The browser operator account is independent of inference credentials.
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier, password_hash::SaltString};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use rusqlite::{Connection, OpenFlags, params};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};

pub(super) type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
const DB: &str = "operator.sqlite3";
const CODE: &str = "setup-code";

#[derive(Debug, PartialEq)]
pub(super) enum LoginError {
    Invalid,
    AlreadyConfigured,
    Internal,
}

pub(super) struct Accounts {
    db: Connection,
    code_file: PathBuf,
    _directory_lock: File,
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

pub(super) fn random_token() -> io::Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|_| io::Error::other("random source unavailable"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

pub(super) fn digest(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

fn private(path: &Path, directory: bool) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.uid() != unsafe { libc::geteuid() }
        || meta.mode() & 0o077 != 0
        || if directory {
            !meta.is_dir()
        } else {
            !meta.is_file() || meta.nlink() != 1
        }
    {
        return Err(invalid(
            "dashboard state must be private, owned by the router user, and not linked",
        ));
    }
    Ok(())
}

impl Accounts {
    // The state directory is the initialization marker. Never recreate a missing
    // database inside it, even if setup had not finished before the last shutdown.
    pub(super) fn open(dir: &Path) -> Result<Self> {
        let new = match DirBuilder::new().mode(0o700).create(dir) {
            Ok(()) => true,
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => false,
            Err(err) => return Err(err.into()),
        };
        private(dir, true)?;
        let directory_lock = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(dir)?;
        if unsafe { libc::flock(directory_lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(io::Error::other("cannot lock dashboard state directory").into());
        }
        let path = dir.join(DB);
        let code_file = dir.join(CODE);
        if new {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)?;
        }
        private(&path, false)?;
        let db = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        if new {
            let code = random_token()?;
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&code_file)?;
            writeln!(file, "{code}")?;
            file.sync_all()?;
            db.execute_batch("CREATE TABLE operator (
                slot INTEGER PRIMARY KEY CHECK (slot = 1),
                code_hash BLOB, username TEXT, password_hash TEXT,
                CHECK ((code_hash IS NOT NULL AND length(code_hash) = 32 AND username IS NULL AND password_hash IS NULL)
                    OR (code_hash IS NULL AND username IS NOT NULL AND password_hash IS NOT NULL))
            );")?;
            db.execute(
                "INSERT INTO operator (slot, code_hash) VALUES (1, ?1)",
                [digest(&code).as_slice()],
            )?;
            directory_lock.sync_all()?;
            if let Some(parent) = dir.parent() {
                fs::File::open(parent)?.sync_all()?;
            }
        }
        let accounts = Self {
            db,
            code_file,
            _directory_lock: directory_lock,
        };
        if accounts.needs_setup()? {
            private(&accounts.code_file, false)?;
        } else {
            // A crash between the commit and removal cannot reopen onboarding.
            accounts.remove_code();
        }
        Ok(accounts)
    }

    pub(super) fn needs_setup(&self) -> rusqlite::Result<bool> {
        self.db.query_row(
            "SELECT code_hash IS NOT NULL FROM operator WHERE slot = 1",
            [],
            |row| row.get(0),
        )
    }

    fn remove_code(&self) {
        if let Err(err) = fs::remove_file(&self.code_file) {
            if err.kind() != io::ErrorKind::NotFound {
                tracing::warn!(kind = ?err.kind(), "could not remove consumed dashboard setup code");
            }
        }
    }

    pub(super) fn setup(
        &self,
        code: &str,
        username: &str,
        password: &str,
    ) -> std::result::Result<(), LoginError> {
        self.finish_setup(code, Some((username, password)), None)
    }

    pub(super) fn setup_key(
        &self,
        code: &str,
        password_login: Option<(&str, &str)>,
        verifier: [u8; 32],
    ) -> std::result::Result<(), LoginError> {
        self.finish_setup(code, password_login, Some(verifier))
    }

    fn finish_setup(
        &self,
        code: &str,
        password_login: Option<(&str, &str)>,
        key: Option<[u8; 32]>,
    ) -> std::result::Result<(), LoginError> {
        use LoginError::*;
        let (username, password) = password_login.unwrap_or(("@key-only", ""));
        if !self.needs_setup().map_err(|_| Internal)? {
            return Err(AlreadyConfigured);
        }
        if password_login.is_some()
            && (!(3..=64).contains(&username.len())
                || !username
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
                || password.chars().count() < 12
                || password.len() > 1024)
            || code.len() != 43
        {
            return Err(Invalid);
        }
        let expected: Vec<u8> = self
            .db
            .query_row("SELECT code_hash FROM operator WHERE slot = 1", [], |row| {
                row.get(0)
            })
            .map_err(|_| Internal)?;
        // Compare exactly 32 bytes without an early exit.
        let actual = digest(code);
        if !bool::from(subtle::ConstantTimeEq::ct_eq(
            expected.as_slice(),
            actual.as_slice(),
        )) {
            return Err(Invalid);
        }
        let mut salt = [0u8; 16];
        getrandom::fill(&mut salt).map_err(|_| Internal)?;
        let verifier = if password_login.is_some() {
            let salt = SaltString::encode_b64(&salt).map_err(|_| Internal)?;
            Argon2::default()
                .hash_password(password.as_bytes(), &salt)
                .map_err(|_| Internal)?
                .to_string()
        } else {
            "!".to_string()
        };
        let tx = self.db.unchecked_transaction().map_err(|_| Internal)?;
        let changed = tx.execute("UPDATE operator SET code_hash = NULL, username = ?1, password_hash = ?2 WHERE slot = 1 AND code_hash = ?3", params![username, verifier, actual.as_slice()]).map_err(|_| Internal)?;
        if changed != 1 {
            return Err(AlreadyConfigured);
        }
        if let Some(key) = key {
            tx.execute_batch(
                "CREATE TABLE operator_key (
                slot INTEGER PRIMARY KEY CHECK (slot = 1),
                verifier BLOB NOT NULL CHECK (length(verifier) = 32)
            );",
            )
            .map_err(|_| Internal)?;
            tx.execute("INSERT INTO operator_key VALUES (1, ?1)", [key.as_slice()])
                .map_err(|_| Internal)?;
        }
        tx.commit().map_err(|_| Internal)?;
        self.remove_code();
        Ok(())
    }

    pub(super) fn login_key(&self, key: &str) -> std::result::Result<(), LoginError> {
        use LoginError::*;
        if key.len() != 43
            || !key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
        {
            return Err(Invalid);
        }
        let exists: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='operator_key')", [], |r| r.get(0),
        ).map_err(|_| Internal)?;
        if !exists {
            return Err(Invalid);
        }
        let expected: Vec<u8> = self
            .db
            .query_row("SELECT verifier FROM operator_key WHERE slot=1", [], |r| {
                r.get(0)
            })
            .map_err(|_| Internal)?;
        if bool::from(subtle::ConstantTimeEq::ct_eq(
            expected.as_slice(),
            digest(key).as_slice(),
        )) {
            Ok(())
        } else {
            Err(Invalid)
        }
    }

    pub(super) fn login(
        &self,
        username: &str,
        password: &str,
    ) -> std::result::Result<(), LoginError> {
        use LoginError::*;
        if username == "@key-only" || password.len() > 1024 {
            return Err(Invalid);
        }
        let (owner, verifier): (Option<String>, Option<String>) = self
            .db
            .query_row(
                "SELECT username, password_hash FROM operator WHERE slot = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|_| Internal)?;
        let Some(verifier) = verifier else {
            return Err(Invalid);
        };
        let hash = PasswordHash::new(&verifier).map_err(|_| Internal)?;
        let matches = Argon2::default()
            .verify_password(password.as_bytes(), &hash)
            .is_ok();
        if matches && owner.as_deref() == Some(username) {
            Ok(())
        } else {
            Err(Invalid)
        }
    }
}
