use super::{SharedStore, Store, random_token, token_hash, unix_time};
use crate::{
    AppError, AppResult,
    mail::{EmailLink, Purpose},
};
use anyhow::Result;
use argon2::{
    Argon2, Params, PasswordHash, PasswordHasher, PasswordVerifier, password_hash::SaltString,
};
use c2kit_common::{valid_device_host, valid_token};
use hyper::StatusCode;
use openssl::rand::rand_bytes;
use rusqlite::{Connection, OptionalExtension, params};
use std::time::{Duration, Instant};

pub const SESSION_AGE: i64 = 8 * 60 * 60;
pub const TERMS_VERSION: &str = "1";

pub enum Login {
    Session(String),
    Verify(Option<EmailLink>),
}

const EMAIL_NO_LONGER_VALID: AppError = AppError::Rejected(
    StatusCode::BAD_REQUEST,
    "This email link is invalid or expired.",
);

fn email_address(address: &str) -> AppResult<&str> {
    let address = address.trim();
    if address.len() <= 254
        && address
            .bytes()
            .all(|byte| byte.is_ascii_graphic() && !matches!(byte, b'<' | b'>' | b',' | b';'))
        && address.split_once('@').is_some_and(|(name, domain)| {
            !name.is_empty() && domain.contains('.') && valid_device_host(domain)
        })
    {
        return Ok(address);
    }
    Err(AppError::Rejected(
        StatusCode::BAD_REQUEST,
        "Enter a valid email address.",
    ))
}

fn hash_password(password: &str) -> Result<String> {
    let mut salt = [0; 16];
    rand_bytes(&mut salt)?;
    let salt = SaltString::encode_b64(&salt)?;
    let params = Params::new(65_536, 2, 1, Some(32))?;
    Ok(
        Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params)
            .hash_password(password.as_bytes(), &salt)?
            .to_string(),
    )
}

fn validate_password(password: &str) -> AppResult<()> {
    if password.len() > 128 || password.chars().take(8).count() < 8 {
        return Err(AppError::Rejected(
            StatusCode::BAD_REQUEST,
            "Use at least 8 characters and at most 128 bytes.",
        ));
    }
    Ok(())
}

#[derive(Default)]
struct RateLimit {
    count: u8,
    until: Option<Instant>,
}

impl RateLimit {
    fn check(&mut self, limit: u8, message: &'static str) -> AppResult<()> {
        let now = Instant::now();
        if self.until.is_none_or(|until| now >= until) {
            self.count = 0;
            self.until = Some(now + Duration::from_secs(60));
        }
        if self.count >= limit {
            return Err(AppError::Rejected(StatusCode::TOO_MANY_REQUESTS, message));
        }
        self.count += 1;
        Ok(())
    }
}

// Serialize password work, but leave the database available to device check-ins.
pub struct Accounts {
    store: SharedStore,
    dummy_password: String,
    registrations: RateLimit,
    logins: RateLimit,
    recoveries: RateLimit,
}

impl Accounts {
    pub fn new(store: SharedStore) -> Result<Self> {
        Ok(Self {
            store,
            dummy_password: hash_password(&random_token()?)?,
            registrations: RateLimit::default(),
            logins: RateLimit::default(),
            recoveries: RateLimit::default(),
        })
    }

    pub fn register(
        &mut self,
        address: &str,
        password: &str,
        terms_version: Option<&str>,
    ) -> AppResult<Option<EmailLink>> {
        validate_password(password)?;
        self.registrations
            .check(12, "Too many signup requests. Try again in a minute.")?;
        let address = email_address(address)?;
        let username = address.to_ascii_lowercase();
        let hash = hash_password(password)?;
        let mut store = self.store.blocking_lock();
        let tx = store.db.transaction()?;
        let rows = tx.execute(
            "INSERT INTO accounts (username, password, email_address) VALUES (?1, ?2, ?3)
             ON CONFLICT(username) DO NOTHING",
            params![username, hash, address],
        )?;
        if rows == 0 {
            return Ok(None);
        }
        if let Some(version) = terms_version {
            tx.execute(
                "INSERT INTO terms_acceptances (username, version, accepted_at) VALUES (?1, ?2, ?3)",
                params![username, version, unix_time()],
            )?;
        }
        let link = Self::issue_link(&tx, &username, Purpose::Verify)?;
        tx.commit()?;
        Ok(link)
    }

    pub fn login(&mut self, address: &str, password: &str, old_token: &str) -> AppResult<Login> {
        let incorrect =
            || AppError::Rejected(StatusCode::UNAUTHORIZED, "Email or password is incorrect.");
        let username = email_address(address)
            .map_err(|_| incorrect())?
            .to_ascii_lowercase();
        if password.is_empty() || password.len() > 128 {
            return Err(incorrect());
        }
        self.logins
            .check(30, "Too many sign-in attempts. Try again in a minute.")?;
        let account: Option<(String, bool)> = self
            .store
            .blocking_lock()
            .db
            .query_row(
                "SELECT password, email_verified FROM accounts WHERE username = ?1",
                [&username],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let hash = account
            .as_ref()
            .map_or(&self.dummy_password, |(hash, _)| hash);
        let verified = PasswordHash::new(hash).is_ok_and(|hash| {
            Argon2::default()
                .verify_password(password.as_bytes(), &hash)
                .is_ok()
        });
        let Some((_, email_verified)) = account.filter(|_| verified) else {
            return Err(incorrect());
        };
        let mut store = self.store.blocking_lock();
        let tx = store.db.transaction()?;
        if !email_verified {
            let link = Self::issue_link(&tx, &username, Purpose::Verify)?;
            tx.commit()?;
            return Ok(Login::Verify(link));
        }
        let now = unix_time();
        let token = random_token()?;
        tx.execute(
            "DELETE FROM sessions WHERE expires <= ?1 OR token = ?2",
            params![now, token_hash(old_token)],
        )?;
        tx.execute(
            "INSERT INTO sessions (token, username, expires) VALUES (?1, ?2, ?3)",
            params![token_hash(&token), username, now + SESSION_AGE],
        )?;
        tx.commit()?;
        Ok(Login::Session(token))
    }

    fn issue_link(
        db: &Connection,
        username: &str,
        purpose: Purpose,
    ) -> AppResult<Option<EmailLink>> {
        let now = unix_time();
        let lifetime = purpose.lifetime();
        let token = random_token()?;
        let digest = token_hash(&token);
        // Each account can receive one link per purpose per minute.
        let address: Option<String> = db.query_row(
            "INSERT INTO account_email_links (username, purpose, digest, expires)
             SELECT username, ?2, ?3, ?4 FROM accounts WHERE username = ?1
                AND email_verified = (?2 = 'reset-password')
             ON CONFLICT(username, purpose) DO UPDATE SET digest = excluded.digest, expires = excluded.expires
             WHERE account_email_links.expires <= ?5
             RETURNING (SELECT email_address FROM accounts WHERE username = ?1)",
            params![username, purpose.name(), digest, now + lifetime, now + lifetime - 60],
            |row| row.get(0),
        ).optional()?;
        Ok(address.map(|address| EmailLink {
            address,
            token,
            digest,
            purpose,
        }))
    }

    pub fn verify_email(&mut self, token: &str) -> AppResult<()> {
        let mut store = self.store.blocking_lock();
        let tx = store.db.transaction()?;
        let username = Self::use_link(&tx, token, Purpose::Verify)?;
        let rows = tx.execute(
            "UPDATE accounts SET email_verified = 1 WHERE username = ?1
               AND NOT EXISTS (SELECT 1 FROM accounts existing
                  WHERE existing.email_address = accounts.email_address AND existing.email_verified = 1)",
            [&username],
        )?;
        if rows != 1 {
            return Err(AppError::Rejected(
                StatusCode::CONFLICT,
                "This email address is already verified for another account.",
            ));
        }
        tx.commit()?;
        Ok(())
    }

    pub fn request_reset(&mut self, address: &str) -> AppResult<Option<EmailLink>> {
        self.recoveries.check(
            20,
            "Too many password reset requests. Try again in a minute.",
        )?;
        let username = email_address(address)?.to_ascii_lowercase();
        Self::issue_link(&self.store.blocking_lock().db, &username, Purpose::Reset)
    }

    pub fn reset_password(&mut self, token: &str, password: &str) -> AppResult<()> {
        validate_password(password)?;
        // Avoid hashing an invalid request. Consume the link only in the final transaction.
        let valid: bool = self.store.blocking_lock().db.query_row(
            "SELECT EXISTS(SELECT 1 FROM account_email_links WHERE purpose = ?1 AND digest = ?2 AND expires > ?3)",
            params![Purpose::Reset.name(), token_hash(token), unix_time()], |row| row.get(0),
        )?;
        if !valid {
            return Err(EMAIL_NO_LONGER_VALID);
        }
        let hash = hash_password(password)?;
        let mut store = self.store.blocking_lock();
        let tx = store.db.transaction()?;
        let username = Self::use_link(&tx, token, Purpose::Reset)?;
        tx.execute(
            "UPDATE accounts SET password = ?1 WHERE username = ?2",
            params![hash, username],
        )?;
        tx.execute("DELETE FROM sessions WHERE username = ?1", [&username])?;
        tx.commit()?;
        Ok(())
    }

    fn use_link(db: &Connection, token: &str, purpose: Purpose) -> AppResult<String> {
        if !valid_token(token.as_bytes()) {
            return Err(EMAIL_NO_LONGER_VALID);
        }
        db.query_row(
            "DELETE FROM account_email_links WHERE purpose = ?1 AND digest = ?2 AND expires > ?3 RETURNING username",
            params![purpose.name(), token_hash(token), unix_time()], |row| row.get(0),
        ).optional()?.ok_or(EMAIL_NO_LONGER_VALID)
    }
}

impl Store {
    pub fn account(&self, token: &str, message: &'static str) -> AppResult<String> {
        if valid_token(token.as_bytes())
            && let Some(username) = self
                .db
                .query_row(
                    "SELECT username FROM sessions WHERE token = ?1 AND expires > ?2",
                    params![token_hash(token), unix_time()],
                    |row| row.get(0),
                )
                .optional()?
        {
            return Ok(username);
        }
        Err(AppError::Rejected(StatusCode::UNAUTHORIZED, message))
    }

    pub fn logout(&self, token: &str) -> AppResult<()> {
        if valid_token(token.as_bytes()) {
            self.db
                .execute("DELETE FROM sessions WHERE token = ?1", [token_hash(token)])?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn email_verification_and_password_reset_are_single_use() {
        let db = Store::open(Path::new(":memory:")).unwrap();
        let store = SharedStore::new(tokio::sync::Mutex::new(db));
        let mut accounts = Accounts::new(store.clone()).unwrap();
        let signup = accounts
            .register(
                "camera@example.com",
                "initial password",
                Some(TERMS_VERSION),
            )
            .unwrap()
            .unwrap();
        assert!(
            accounts
                .register("CAMERA@example.com", "duplicate password", None)
                .unwrap()
                .is_none()
        );
        let (version, accepted_at): (String, i64) = store
            .blocking_lock()
            .db
            .query_row(
                "SELECT version, accepted_at FROM terms_acceptances WHERE username = ?1",
                ["camera@example.com"],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(version, TERMS_VERSION);
        assert!(accepted_at > 0);
        assert!(matches!(
            accounts.login("CAMERA@example.com", "initial password", ""),
            Ok(Login::Verify(None))
        ));
        assert!(accounts.verify_email(&signup.token).is_ok());
        assert!(accounts.verify_email(&signup.token).is_err());
        let Login::Session(session) = accounts
            .login("CAMERA@example.com", "initial password", "")
            .unwrap()
        else {
            panic!("Verified account could not sign in");
        };

        let reset = accounts
            .request_reset("CAMERA@example.com")
            .unwrap()
            .unwrap();
        assert_eq!(reset.address, "camera@example.com");
        assert!(accounts.verify_email(&reset.token).is_err());
        assert!(
            accounts
                .reset_password(&reset.token, "replacement password")
                .is_ok()
        );
        assert!(
            accounts
                .reset_password(&reset.token, "another password")
                .is_err()
        );
        assert!(store.blocking_lock().account(&session, "Sign in.").is_err());
        assert!(
            accounts
                .login("CAMERA@example.com", "initial password", "")
                .is_err()
        );
        assert!(matches!(
            accounts.login("camera@example.com", "replacement password", ""),
            Ok(Login::Session(_))
        ));
    }
}
