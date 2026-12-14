use super::{DEVICE_NOT_FOUND, Store};
use crate::{AppError, AppResult};
use anyhow::{Context, Result};
use c2kit_common::{DeviceAction, DeviceJob, JobResult};
use hyper::StatusCode;
use rusqlite::{OptionalExtension, params};
use std::{
    fs::{self, File},
    io::ErrorKind,
    path::PathBuf,
};

impl Store {
    pub fn firmware_upload_dir(&self, username: &str, id: i64) -> AppResult<PathBuf> {
        let status = self.db.query_row(
            "SELECT json_type(specs, '$.firmware_upload') IS 'true',
                    EXISTS(SELECT 1 FROM firmware_updates WHERE device_id = devices.id AND state = 'queued')
             FROM devices WHERE username = ?1 AND id = ?2",
            params![username, id],
            |row| Ok((row.get::<_, bool>(0)?, row.get::<_, bool>(1)?)),
        ).optional()?;
        let (supported, busy) = status.ok_or(DEVICE_NOT_FOUND)?;
        if !supported {
            return Err(AppError::Rejected(
                StatusCode::CONFLICT,
                "Update the device firmware to enable Cloud ZIP uploads.",
            ));
        }
        if busy {
            return Err(AppError::Rejected(
                StatusCode::CONFLICT,
                "This device already has work queued.",
            ));
        }
        Ok(self.firmware_dir.clone())
    }

    pub fn queue_firmware_upload(
        &mut self,
        username: &str,
        id: i64,
        archive: tempfile::NamedTempFile,
        bytes: u64,
        sha256: String,
    ) -> AppResult<()> {
        // Recheck ownership and queue state after the upload finishes.
        let dir = self.firmware_upload_dir(username, id)?;
        let tx = self.db.transaction()?;
        // A fresh ID prevents an old boot receipt from completing a new upload.
        tx.execute(
            "INSERT OR REPLACE INTO firmware_updates (device_id, bytes, sha256) VALUES (?1, ?2, ?3)",
            params![id, u32::try_from(bytes).context("Invalid ZIP size")?, sha256],
        )?;
        archive
            .persist(dir.join(format!("{id}.zip")))
            .context("Save firmware upload.")?;
        if let Err(error) = tx.commit() {
            self.remove_firmware(id);
            return Err(error.into());
        }
        Ok(())
    }

    pub(super) fn finish_firmware(&self, device: i64, result: JobResult) -> AppResult<()> {
        let state = if result.success { "complete" } else { "failed" };
        let changed = self.db.execute(
            "UPDATE firmware_updates SET state = ?1, detail = substr(?2, 1, 160)
             WHERE device_id = ?3 AND id = ?4 AND state = 'queued'",
            params![state, result.detail, device, result.id],
        )?;
        if changed == 1 {
            self.remove_firmware(device);
        }
        Ok(())
    }

    pub fn pending_firmware(&self, device: i64) -> AppResult<Option<(DeviceJob, File, u64)>> {
        let pending = self.db.query_row(
            "SELECT id, bytes, sha256 FROM firmware_updates WHERE device_id = ?1 AND state = 'queued'",
            [device],
            |row| Ok((row.get(0)?, u64::from(row.get::<_, u32>(1)?), row.get(2)?)),
        ).optional()?;
        let Some((id, bytes, sha256)) = pending else {
            return Ok(None);
        };
        if let Ok(file) = File::open(self.firmware_dir.join(format!("{device}.zip")))
            && file
                .metadata()
                .is_ok_and(|metadata| metadata.len() == bytes)
        {
            let action = DeviceAction::FirmwareUpload { bytes, sha256 };
            return Ok(Some((DeviceJob { id, action }, file, bytes)));
        }
        self.finish_firmware(
            device,
            JobResult {
                id,
                success: false,
                detail: "Firmware ZIP unavailable. Upload it again.".into(),
            },
        )?;
        Ok(None)
    }

    pub(super) fn remove_firmware(&self, id: i64) {
        if let Err(error) = fs::remove_file(self.firmware_dir.join(format!("{id}.zip")))
            && error.kind() != ErrorKind::NotFound
        {
            eprintln!("Remove firmware upload {id}: {error}");
        }
    }

    pub(super) fn clean_firmware_uploads(&self) -> Result<()> {
        let entries = match fs::read_dir(&self.firmware_dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error).context("Read firmware uploads."),
        };
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if !entry.file_type()?.is_file() {
                continue;
            }
            if let Some(id) = name
                .strip_suffix(".zip")
                .and_then(|id| id.parse::<i64>().ok())
            {
                let queued = self.db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM firmware_updates
                     WHERE device_id = ?1 AND state = 'queued')",
                    [id],
                    |row| row.get::<_, bool>(0),
                )?;
                if !queued {
                    self.remove_firmware(id);
                }
            } else if name.starts_with(".tmp") {
                fs::remove_file(entry.path()).context("Remove interrupted firmware upload.")?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_the_current_upload_can_be_completed() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("test.sqlite3");
        let mut store = Store::open(&db).unwrap();
        let user = "test@example.com";
        store
            .db
            .execute(
                "INSERT INTO accounts (username, password, email_address) VALUES (?1, '', ?1)",
                [user],
            )
            .unwrap();
        let (id, key) = store.issue_device_key(user, None).unwrap();
        let specs = json!({"firmware_upload": true});
        store.check_in(&key, "localhost", &specs, None).unwrap();
        let upload = |store: &mut Store| {
            let zip = tempfile::NamedTempFile::new_in(tmp.path()).unwrap();
            fs::write(zip.path(), b"test").unwrap();
            store.queue_firmware_upload(user, id, zip, 4, "hash".into())
        };
        fs::create_dir(&store.firmware_dir).unwrap();
        assert!(upload(&mut store).is_ok());
        assert!(upload(&mut store).is_err());
        drop(store);

        let mut store = Store::open(&db).unwrap();
        let (job, _, bytes) = store.pending_firmware(id).unwrap().unwrap();
        assert_eq!(bytes, 4);
        let receipt = || JobResult {
            id: job.id,
            success: true,
            detail: "booted".into(),
        };
        store
            .check_in(&key, "localhost", &specs, Some(receipt()))
            .unwrap();
        let data = store.devices(user).unwrap();
        assert_eq!(data["devices"][0]["firmwareState"], "complete");
        assert!(!store.firmware_dir.join(format!("{id}.zip")).exists());
        assert!(upload(&mut store).is_ok());
        store
            .check_in(&key, "localhost", &specs, Some(receipt()))
            .unwrap();
        assert!(store.pending_firmware(id).unwrap().is_some());
        assert!(store.delete_device(user, id).is_ok());
        assert!(store.pending_firmware(id).unwrap().is_none());
    }
}
