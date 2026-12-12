use std::fs;
use std::path::{Path, PathBuf};

use hmac::{Hmac, KeyInit, Mac};
use rand::{rngs::OsRng, RngCore};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{
    blocking, AppState, Issued, Link, Material, RequestIdentity, Result, Target, MISSING,
    UNAVAILABLE,
};

pub(super) struct Store {
    config_dir: PathBuf,
    scope: [u8; 32],
}

pub(super) struct Record {
    id: String,
    digest: [u8; 32],
}

impl Store {
    pub(super) async fn for_project(
        app: &AppState,
        identity: &RequestIdentity,
        root: &Path,
    ) -> Result<Self> {
        let project = identity.project.as_ref().ok_or(MISSING)?;
        let accounts = identity.accounts.clone();
        let state = blocking(move || accounts.state().map_err(|_| UNAVAILABLE)).await?;
        if state.mode() != refact_auth_core::MultiUserMode::On {
            return Err(MISSING);
        }
        let owner = state.owner().ok_or(MISSING)?;
        // Keep capabilities outside untrusted checkouts. Reusing either a mount name or a
        // directory alone, or resetting the account store, must not revive another grant.
        let mut hash = Sha256::new();
        for field in [
            owner.as_str().as_bytes(),
            project.as_str().as_bytes(),
            root.as_os_str().as_encoded_bytes(),
        ] {
            hash.update((field.len() as u64).to_be_bytes());
            hash.update(field);
        }
        let scope = hash.finalize().into();
        Ok(Self {
            config_dir: app.gcx.config_dir.clone(),
            scope,
        })
    }

    fn open(&self, write: bool) -> Result<Option<Connection>> {
        let dir = dunce::canonicalize(&self.config_dir)
            .map_err(|_| UNAVAILABLE)?
            .join("public-links");
        if write {
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(&dir) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(_) => return Err(UNAVAILABLE),
            }
        }
        let path = dir.join(format!("{}.sqlite", hex::encode(self.scope)));
        let flags = if write {
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE
        } else {
            if !path.try_exists().map_err(|_| UNAVAILABLE)? {
                return Ok(None);
            }
            OpenFlags::SQLITE_OPEN_READ_ONLY
        };
        let db = Connection::open_with_flags(path, flags | OpenFlags::SQLITE_OPEN_NOFOLLOW)
            .map_err(|_| UNAVAILABLE)?;
        if write {
            db.execute_batch(
                "CREATE TABLE IF NOT EXISTS links (
                id TEXT PRIMARY KEY NOT NULL, digest BLOB UNIQUE NOT NULL,
                target TEXT NOT NULL, material TEXT NOT NULL, binding BLOB NOT NULL
            )",
            )
            .map_err(|_| UNAVAILABLE)?;
        }
        Ok(Some(db))
    }

    fn digest(&self, code: &str) -> [u8; 32] {
        Sha256::new()
            .chain_update(b"refact-public-link-v1\0")
            .chain_update(self.scope)
            .chain_update(code.as_bytes())
            .finalize()
            .into()
    }

    // A modified target, snapshot or revision must never be served under an existing code.
    fn binding(
        &self,
        code: &str,
        id: &str,
        target: &str,
        material: &str,
    ) -> Hmac<sha2_observation::Sha256> {
        let mut mac = Hmac::<sha2_observation::Sha256>::new_from_slice(code.as_bytes())
            .expect("HMAC accepts arbitrary keys");
        mac.update(&self.scope);
        for field in [id, target, material] {
            mac.update(&(field.len() as u64).to_be_bytes());
            mac.update(field.as_bytes());
        }
        mac
    }

    pub(super) fn issue(&self, target: Target, material: Material) -> Result<Issued> {
        let id = Uuid::new_v4();
        let mut random = [0; 32];
        OsRng.try_fill_bytes(&mut random).map_err(|_| UNAVAILABLE)?;
        let code = hex::encode(random);
        let target = serde_json::to_string(&target).map_err(|_| UNAVAILABLE)?;
        let material = serde_json::to_string(&material).map_err(|_| UNAVAILABLE)?;
        let binding = self
            .binding(&code, &id.to_string(), &target, &material)
            .finalize()
            .into_bytes();
        self.open(true)?.ok_or(UNAVAILABLE)?.execute(
            "INSERT INTO links(id, digest, target, material, binding) VALUES(?1, ?2, ?3, ?4, ?5)",
            params![id.to_string(), &self.digest(&code)[..], target, material, &binding[..]],
        ).map_err(|_| UNAVAILABLE)?;
        Ok(Issued {
            id,
            code,
        })
    }

    pub(super) fn list(&self) -> Result<Vec<Link>> {
        let Some(db) = self.open(false)? else {
            return Ok(Vec::new());
        };
        let mut stmt = db
            .prepare("SELECT id, target FROM links ORDER BY rowid")
            .map_err(|_| UNAVAILABLE)?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|_| UNAVAILABLE)?;
        rows.map(|row| {
            let (id, target) = row.map_err(|_| UNAVAILABLE)?;
            Ok(Link::new(
                id.parse().map_err(|_| UNAVAILABLE)?,
                serde_json::from_str(&target).map_err(|_| UNAVAILABLE)?,
            ))
        })
        .collect()
    }

    pub(super) fn revoke(&self, id: Uuid) -> Result<()> {
        let deleted = self
            .open(true)?
            .ok_or(UNAVAILABLE)?
            .execute("DELETE FROM links WHERE id=?1", [id.to_string()])
            .map_err(|_| UNAVAILABLE)?;
        if deleted != 1 {
            return Err(MISSING);
        }
        Ok(())
    }

    pub(super) fn lookup(&self, code: &str) -> Result<(Record, Target, Material)> {
        let digest = self.digest(code);
        let db = self.open(false)?.ok_or(MISSING)?;
        let (id, target, material, binding): (String, String, String, Vec<u8>) = db
            .query_row(
                "SELECT id, target, material, binding FROM links WHERE digest=?1",
                [&digest[..]],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()
            .map_err(|_| UNAVAILABLE)?
            .ok_or(MISSING)?;
        self.binding(code, &id, &target, &material)
            .verify_slice(&binding)
            .map_err(|_| MISSING)?;
        Ok((
            Record {
                id,
                digest,
            },
            serde_json::from_str(&target).map_err(|_| UNAVAILABLE)?,
            serde_json::from_str(&material).map_err(|_| UNAVAILABLE)?,
        ))
    }

    pub(super) fn recheck(&self, record: Record) -> Result<()> {
        let db = self.open(false)?.ok_or(MISSING)?;
        db.query_row(
            "SELECT 1 FROM links WHERE id=?1 AND digest=?2",
            params![record.id, &record.digest[..]],
            |_| Ok(()),
        )
        .optional()
        .map_err(|_| UNAVAILABLE)?
        .ok_or(MISSING)
    }
}
