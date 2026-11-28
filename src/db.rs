use rusqlite::{Connection, params};
use std::sync::Mutex;
use tracing::info;

pub struct Database {
    conn: Mutex<Connection>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Mapping {
    pub id: String,
    pub forge_type: String,
    pub repo_full_name: String,
    pub forge_repo_id: Option<i64>,
    pub railway_service_id: String,
    pub railway_environment_id: String,
    pub webhook_secret: String,
    pub deploy_branch: Option<String>,
    pub webhook_id: Option<String>,
    pub root_directory: Option<String>,
    pub created_at: i64,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Credential {
    pub id: String,
    pub cred_type: String,
    pub credential_data: Vec<u8>,
    pub label: String,
    pub created_at: i64,
}

#[derive(Debug, Clone)]
pub struct Session {
    pub token_hash: String,
    pub credential_id: Option<String>,
    pub created_at: i64,
    pub expires_at: i64,
}

impl Database {
    pub fn open(path: &str) -> Result<Self, String> {
        // Ensure parent directory exists
        if let Some(parent) = std::path::Path::new(path).parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create data directory: {e}"))?;
        }

        let conn = Connection::open(path)
            .map_err(|e| format!("Failed to open database: {e}"))?;

        let db = Self {
            conn: Mutex::new(conn),
        };
        db.migrate()?;
        Ok(db)
    }

    fn migrate(&self) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        info!("Running database migrations");

        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS credentials (
                id TEXT PRIMARY KEY,
                type TEXT NOT NULL,
                credential_data BLOB NOT NULL,
                label TEXT NOT NULL,
                created_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS mappings (
                id TEXT PRIMARY KEY,
                forge_type TEXT NOT NULL DEFAULT 'gitea',
                repo_full_name TEXT NOT NULL,
                forge_repo_id INTEGER,
                railway_service_id TEXT NOT NULL,
                railway_environment_id TEXT NOT NULL,
                webhook_secret TEXT NOT NULL,
                deploy_branch TEXT,
                webhook_id TEXT,
                root_directory TEXT,
                created_at INTEGER NOT NULL,
                UNIQUE(repo_full_name, railway_service_id, railway_environment_id)
            );

            CREATE TABLE IF NOT EXISTS sessions (
                token_hash TEXT PRIMARY KEY,
                credential_id TEXT,
                created_at INTEGER NOT NULL,
                expires_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS webauthn_state (
                challenge_id TEXT PRIMARY KEY,
                state_json TEXT NOT NULL,
                state_type TEXT NOT NULL,
                created_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS cli_auth_requests (
                auth_id TEXT PRIMARY KEY,
                session_token TEXT,
                created_at INTEGER NOT NULL,
                expires_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS browser_grants (
                grant_id_hash TEXT PRIMARY KEY,
                created_at INTEGER NOT NULL,
                expires_at INTEGER NOT NULL
            );
            ",
        )
        .map_err(|e| format!("Migration failed: {e}"))?;

        // Add forge_repo_id column to existing databases
        let _ = conn.execute("ALTER TABLE mappings ADD COLUMN forge_repo_id INTEGER", []);

        // Add root_directory column to existing databases
        let _ = conn.execute("ALTER TABLE mappings ADD COLUMN root_directory TEXT", []);

        // Migrate UNIQUE constraint to UNIQUE(repo_full_name, railway_service_id, railway_environment_id).
        // Handles both the original UNIQUE(repo_full_name) and the intermediate
        // UNIQUE(repo_full_name, railway_service_id) constraints.
        // SQLite doesn't support DROP CONSTRAINT, so we recreate the table.
        let needs_migration: bool = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name='mappings'",
                [],
                |row| row.get::<_, String>(0),
            )
            .map(|sql| !sql.contains("UNIQUE(repo_full_name, railway_service_id, railway_environment_id)"))
            .unwrap_or(false);

        if needs_migration {
            conn.execute_batch(
                "
                CREATE TABLE mappings_new (
                    id TEXT PRIMARY KEY,
                    forge_type TEXT NOT NULL DEFAULT 'gitea',
                    repo_full_name TEXT NOT NULL,
                    forge_repo_id INTEGER,
                    railway_service_id TEXT NOT NULL,
                    railway_environment_id TEXT NOT NULL,
                    webhook_secret TEXT NOT NULL,
                    deploy_branch TEXT,
                    webhook_id TEXT,
                    root_directory TEXT,
                    created_at INTEGER NOT NULL,
                    UNIQUE(repo_full_name, railway_service_id, railway_environment_id)
                );
                INSERT INTO mappings_new SELECT id, forge_type, repo_full_name, forge_repo_id, railway_service_id, railway_environment_id, webhook_secret, deploy_branch, webhook_id, root_directory, created_at FROM mappings;
                DROP TABLE mappings;
                ALTER TABLE mappings_new RENAME TO mappings;
                ",
            )
            .map_err(|e| format!("UNIQUE constraint migration failed: {e}"))?;
            info!("Migrated mappings table: UNIQUE constraint now includes railway_environment_id");
        }

        info!("Migrations complete");
        Ok(())
    }

    // Mapping CRUD

    pub fn get_mapping_by_id(&self, id: &str) -> Result<Option<Mapping>, String> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id, forge_type, repo_full_name, forge_repo_id, railway_service_id, railway_environment_id, webhook_secret, deploy_branch, webhook_id, root_directory, created_at FROM mappings WHERE id = ?1",
            params![id],
            |row| row_to_mapping(row),
        )
        .optional()
        .map_err(|e| format!("Failed to query mapping by id: {e}"))
    }

    pub fn insert_mapping(&self, mapping: &Mapping) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO mappings (id, forge_type, repo_full_name, forge_repo_id, railway_service_id, railway_environment_id, webhook_secret, deploy_branch, webhook_id, root_directory, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                mapping.id,
                mapping.forge_type,
                mapping.repo_full_name,
                mapping.forge_repo_id,
                mapping.railway_service_id,
                mapping.railway_environment_id,
                mapping.webhook_secret,
                mapping.deploy_branch,
                mapping.webhook_id,
                mapping.root_directory,
                mapping.created_at,
            ],
        )
        .map_err(|e| format!("Failed to insert mapping: {e}"))?;
        Ok(())
    }

    /// Get all mappings for a repo (supports monorepo with multiple services/environments).
    pub fn get_mappings_by_repo(&self, repo_full_name: &str) -> Result<Vec<Mapping>, String> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT id, forge_type, repo_full_name, forge_repo_id, railway_service_id, railway_environment_id, webhook_secret, deploy_branch, webhook_id, root_directory, created_at FROM mappings WHERE repo_full_name = ?1")
            .map_err(|e| format!("Failed to prepare query: {e}"))?;
        let mappings = stmt
            .query_map(params![repo_full_name], row_to_mapping)
            .map_err(|e| format!("Failed to query mappings: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("Failed to collect mappings: {e}"))?;
        Ok(mappings)
    }

    /// Get all mappings by forge repo ID (supports monorepo with multiple services).
    pub fn get_mappings_by_forge_repo_id(&self, forge_repo_id: i64) -> Result<Vec<Mapping>, String> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT id, forge_type, repo_full_name, forge_repo_id, railway_service_id, railway_environment_id, webhook_secret, deploy_branch, webhook_id, root_directory, created_at FROM mappings WHERE forge_repo_id = ?1")
            .map_err(|e| format!("Failed to prepare query: {e}"))?;
        let mappings = stmt
            .query_map(params![forge_repo_id], row_to_mapping)
            .map_err(|e| format!("Failed to query mappings: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("Failed to collect mappings: {e}"))?;
        Ok(mappings)
    }

    /// Update the stored repo name (e.g. after a rename detected via webhook).
    pub fn update_mapping_repo_name(&self, id: &str, new_name: &str) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE mappings SET repo_full_name = ?1 WHERE id = ?2",
            params![new_name, id],
        )
        .map_err(|e| format!("Failed to update mapping repo name: {e}"))?;
        Ok(())
    }

    pub fn list_mappings(&self) -> Result<Vec<Mapping>, String> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT id, forge_type, repo_full_name, forge_repo_id, railway_service_id, railway_environment_id, webhook_secret, deploy_branch, webhook_id, root_directory, created_at FROM mappings ORDER BY created_at")
            .map_err(|e| format!("Failed to prepare query: {e}"))?;

        let mappings = stmt
            .query_map([], |row| row_to_mapping(row))
            .map_err(|e| format!("Failed to query mappings: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("Failed to collect mappings: {e}"))?;

        Ok(mappings)
    }

    pub fn update_mapping_webhook_id(&self, id: &str, webhook_id: i64) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE mappings SET webhook_id = ?1 WHERE id = ?2",
            params![webhook_id.to_string(), id],
        )
        .map_err(|e| format!("Failed to update mapping: {e}"))?;
        Ok(())
    }

    pub fn delete_mapping(&self, id: &str) -> Result<bool, String> {
        let conn = self.conn.lock().unwrap();
        let rows = conn
            .execute("DELETE FROM mappings WHERE id = ?1", params![id])
            .map_err(|e| format!("Failed to delete mapping: {e}"))?;
        Ok(rows > 0)
    }

    // Credential CRUD

    pub fn insert_credential(&self, cred: &Credential) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO credentials (id, type, credential_data, label, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![cred.id, cred.cred_type, cred.credential_data, cred.label, cred.created_at],
        )
        .map_err(|e| format!("Failed to insert credential: {e}"))?;
        Ok(())
    }

    pub fn list_credentials(&self) -> Result<Vec<Credential>, String> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT id, type, credential_data, label, created_at FROM credentials ORDER BY created_at")
            .map_err(|e| format!("Failed to prepare query: {e}"))?;

        let creds = stmt
            .query_map([], |row| {
                Ok(Credential {
                    id: row.get(0)?,
                    cred_type: row.get(1)?,
                    credential_data: row.get(2)?,
                    label: row.get(3)?,
                    created_at: row.get(4)?,
                })
            })
            .map_err(|e| format!("Failed to query credentials: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("Failed to collect credentials: {e}"))?;

        Ok(creds)
    }

    pub fn delete_credential(&self, id: &str) -> Result<bool, String> {
        let conn = self.conn.lock().unwrap();
        // Prevent deleting the last credential (lockout protection)
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM credentials", [], |row| row.get(0))
            .map_err(|e| format!("Failed to count credentials: {e}"))?;
        if count <= 1 && count > 0 {
            return Err("Cannot delete the last credential - would cause lockout".into());
        }
        let rows = conn
            .execute("DELETE FROM credentials WHERE id = ?1", params![id])
            .map_err(|e| format!("Failed to delete credential: {e}"))?;
        Ok(rows > 0)
    }

    pub fn update_credential_label(&self, id: &str, label: &str) -> Result<bool, String> {
        let conn = self.conn.lock().unwrap();
        let rows = conn
            .execute(
                "UPDATE credentials SET label = ?1 WHERE id = ?2",
                params![label, id],
            )
            .map_err(|e| format!("Failed to update credential label: {e}"))?;
        Ok(rows > 0)
    }

    /// Delete a credential even if it's the last one (re-enters setup mode).
    /// Only use via authenticated session + explicit force flag.
    pub fn force_delete_credential(&self, id: &str) -> Result<bool, String> {
        let conn = self.conn.lock().unwrap();
        let rows = conn
            .execute("DELETE FROM credentials WHERE id = ?1", params![id])
            .map_err(|e| format!("Failed to delete credential: {e}"))?;
        Ok(rows > 0)
    }

    // Session management

    pub fn insert_session(&self, session: &Session) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO sessions (token_hash, credential_id, created_at, expires_at) VALUES (?1, ?2, ?3, ?4)",
            params![session.token_hash, session.credential_id, session.created_at, session.expires_at],
        )
        .map_err(|e| format!("Failed to insert session: {e}"))?;
        Ok(())
    }

    pub fn get_session(&self, token_hash: &str) -> Result<Option<Session>, String> {
        let conn = self.conn.lock().unwrap();
        let now = chrono::Utc::now().timestamp();
        let mut stmt = conn
            .prepare("SELECT token_hash, credential_id, created_at, expires_at FROM sessions WHERE token_hash = ?1 AND expires_at > ?2")
            .map_err(|e| format!("Failed to prepare query: {e}"))?;

        let result = stmt
            .query_row(params![token_hash, now], |row| {
                Ok(Session {
                    token_hash: row.get(0)?,
                    credential_id: row.get(1)?,
                    created_at: row.get(2)?,
                    expires_at: row.get(3)?,
                })
            })
            .optional()
            .map_err(|e| format!("Failed to query session: {e}"))?;

        Ok(result)
    }

    pub fn cleanup_expired_sessions(&self) -> Result<usize, String> {
        let conn = self.conn.lock().unwrap();
        let now = chrono::Utc::now().timestamp();
        let rows = conn
            .execute("DELETE FROM sessions WHERE expires_at <= ?1", params![now])
            .map_err(|e| format!("Failed to cleanup sessions: {e}"))?;
        Ok(rows)
    }

    pub fn clear_all_sessions(&self) -> Result<usize, String> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM sessions", [])
            .map_err(|e| format!("Failed to clear sessions: {e}"))
    }

    // Credential queries by type

    pub fn list_credentials_by_type(&self, cred_type: &str) -> Result<Vec<Credential>, String> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT id, type, credential_data, label, created_at FROM credentials WHERE type = ?1 ORDER BY created_at")
            .map_err(|e| format!("Failed to prepare query: {e}"))?;

        let creds = stmt
            .query_map(params![cred_type], |row| {
                Ok(Credential {
                    id: row.get(0)?,
                    cred_type: row.get(1)?,
                    credential_data: row.get(2)?,
                    label: row.get(3)?,
                    created_at: row.get(4)?,
                })
            })
            .map_err(|e| format!("Failed to query credentials: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("Failed to collect credentials: {e}"))?;

        Ok(creds)
    }

    pub fn update_credential_data(&self, id: &str, data: &[u8]) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE credentials SET credential_data = ?1 WHERE id = ?2",
            params![data, id],
        )
        .map_err(|e| format!("Failed to update credential: {e}"))?;
        Ok(())
    }

    // WebAuthn state management

    pub fn insert_webauthn_state(&self, challenge_id: &str, state_json: &str, state_type: &str) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        let now = chrono::Utc::now().timestamp();
        conn.execute(
            "INSERT INTO webauthn_state (challenge_id, state_json, state_type, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![challenge_id, state_json, state_type, now],
        )
        .map_err(|e| format!("Failed to insert webauthn state: {e}"))?;
        Ok(())
    }

    pub fn get_and_delete_webauthn_state(&self, challenge_id: &str) -> Result<Option<(String, String)>, String> {
        let conn = self.conn.lock().unwrap();
        let now = chrono::Utc::now().timestamp();
        let cutoff = now - 300; // 5 minutes

        let result = conn
            .query_row(
                "SELECT state_json, state_type FROM webauthn_state WHERE challenge_id = ?1 AND created_at > ?2",
                params![challenge_id, cutoff],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(|e| format!("Failed to query webauthn state: {e}"))?;

        if result.is_some() {
            conn.execute(
                "DELETE FROM webauthn_state WHERE challenge_id = ?1",
                params![challenge_id],
            )
            .map_err(|e| format!("Failed to delete webauthn state: {e}"))?;
        }

        Ok(result)
    }

    pub fn cleanup_expired_webauthn_state(&self) -> Result<usize, String> {
        let conn = self.conn.lock().unwrap();
        let cutoff = chrono::Utc::now().timestamp() - 300;
        let rows = conn
            .execute("DELETE FROM webauthn_state WHERE created_at <= ?1", params![cutoff])
            .map_err(|e| format!("Failed to cleanup webauthn state: {e}"))?;
        Ok(rows)
    }

    // CLI auth request management

    pub fn insert_cli_auth(&self, auth_id: &str, expires_at: i64) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        let now = chrono::Utc::now().timestamp();
        conn.execute(
            "INSERT INTO cli_auth_requests (auth_id, session_token, created_at, expires_at) VALUES (?1, NULL, ?2, ?3)",
            params![auth_id, now, expires_at],
        )
        .map_err(|e| format!("Failed to insert CLI auth request: {e}"))?;
        Ok(())
    }

    pub fn get_cli_auth(&self, auth_id: &str) -> Result<Option<(Option<String>, i64)>, String> {
        let conn = self.conn.lock().unwrap();
        let now = chrono::Utc::now().timestamp();
        conn.query_row(
            "SELECT session_token, expires_at FROM cli_auth_requests WHERE auth_id = ?1 AND expires_at > ?2",
            params![auth_id, now],
            |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, i64>(1)?)),
        )
        .optional()
        .map_err(|e| format!("Failed to query CLI auth request: {e}"))
    }

    /// Get and delete an approved CLI auth request (delete-on-read).
    /// Returns the session token if the request was approved, None if pending.
    pub fn take_cli_auth_token(&self, auth_id: &str) -> Result<Option<String>, String> {
        let conn = self.conn.lock().unwrap();
        let now = chrono::Utc::now().timestamp();
        let token = conn.query_row(
            "SELECT session_token FROM cli_auth_requests WHERE auth_id = ?1 AND expires_at > ?2 AND session_token IS NOT NULL",
            params![auth_id, now],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|e| format!("Failed to query CLI auth request: {e}"))?;

        if token.is_some() {
            conn.execute("DELETE FROM cli_auth_requests WHERE auth_id = ?1", params![auth_id])
                .map_err(|e| format!("Failed to delete CLI auth request: {e}"))?;
        }

        Ok(token)
    }

    pub fn approve_cli_auth(&self, auth_id: &str, session_token: &str) -> Result<bool, String> {
        let conn = self.conn.lock().unwrap();
        let now = chrono::Utc::now().timestamp();
        let rows = conn
            .execute(
                "UPDATE cli_auth_requests SET session_token = ?1 WHERE auth_id = ?2 AND expires_at > ?3 AND session_token IS NULL",
                params![session_token, auth_id, now],
            )
            .map_err(|e| format!("Failed to approve CLI auth request: {e}"))?;
        Ok(rows > 0)
    }

    pub fn cleanup_expired_cli_auth(&self) -> Result<usize, String> {
        let conn = self.conn.lock().unwrap();
        let now = chrono::Utc::now().timestamp();
        let rows = conn
            .execute("DELETE FROM cli_auth_requests WHERE expires_at <= ?1", params![now])
            .map_err(|e| format!("Failed to cleanup CLI auth requests: {e}"))?;
        Ok(rows)
    }

    // Browser grant management (one-time tokens that mint a browser session)

    pub fn insert_browser_grant(&self, grant_hash: &str, expires_at: i64) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        let now = chrono::Utc::now().timestamp();
        conn.execute(
            "INSERT INTO browser_grants (grant_id_hash, created_at, expires_at) VALUES (?1, ?2, ?3)",
            params![grant_hash, now, expires_at],
        )
        .map_err(|e| format!("Failed to insert browser grant: {e}"))?;
        Ok(())
    }

    /// Consume a browser grant (delete-on-read). Returns true if the grant existed and was unexpired.
    pub fn take_browser_grant(&self, grant_hash: &str) -> Result<bool, String> {
        let conn = self.conn.lock().unwrap();
        let now = chrono::Utc::now().timestamp();
        let rows = conn
            .execute(
                "DELETE FROM browser_grants WHERE grant_id_hash = ?1 AND expires_at > ?2",
                params![grant_hash, now],
            )
            .map_err(|e| format!("Failed to take browser grant: {e}"))?;
        Ok(rows > 0)
    }

    pub fn cleanup_expired_browser_grants(&self) -> Result<usize, String> {
        let conn = self.conn.lock().unwrap();
        let now = chrono::Utc::now().timestamp();
        let rows = conn
            .execute("DELETE FROM browser_grants WHERE expires_at <= ?1", params![now])
            .map_err(|e| format!("Failed to cleanup browser grants: {e}"))?;
        Ok(rows)
    }
}

fn row_to_mapping(row: &rusqlite::Row) -> rusqlite::Result<Mapping> {
    Ok(Mapping {
        id: row.get(0)?,
        forge_type: row.get(1)?,
        repo_full_name: row.get(2)?,
        forge_repo_id: row.get(3)?,
        railway_service_id: row.get(4)?,
        railway_environment_id: row.get(5)?,
        webhook_secret: row.get(6)?,
        deploy_branch: row.get(7)?,
        webhook_id: row.get(8)?,
        root_directory: row.get(9)?,
        created_at: row.get(10)?,
    })
}

// rusqlite optional helper
trait OptionalExt<T> {
    fn optional(self) -> Result<Option<T>, rusqlite::Error>;
}

impl<T> OptionalExt<T> for Result<T, rusqlite::Error> {
    fn optional(self) -> Result<Option<T>, rusqlite::Error> {
        match self {
            Ok(v) => Ok(Some(v)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e),
        }
    }
}
