//! External, signed anchor for the version log (Ed25519 / NDJSON).
//!
//! Every fallible operation returns the crate's shared error type, so the
//! per-function `# Errors` boilerplate would only repeat the same sentence.
#![allow(clippy::missing_errors_doc)]
#![allow(clippy::result_large_err)] // the crate-wide error taxonomy is shared

use std::path::Path;

use base64::{Engine as _, engine::general_purpose};
use chrono::Utc;
use ferris_core::{Error, Result, ValidationError};
use ferris_db::{Db, Stmt};
use ring::signature::KeyPair;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;

use crate::versioning::TAB_VERSION;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VersionTip {
    pub doctype: String,
    pub docname: String,
    pub version: u32,
    pub hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VersionAnchor {
    pub generated_at: String,
    pub tip_count: u64,
    pub digest: String,
    pub key_id: String,
    pub signature: String,
}

pub async fn collect_tips(db: &Db) -> Result<Vec<VersionTip>> {
    let rows = db
        .fetch_all(&Stmt::raw(format!(
            "SELECT doctype, docname, version, hash FROM {TAB_VERSION} v \
             WHERE version = (SELECT MAX(version) FROM {TAB_VERSION} v2 \
                              WHERE v2.doctype = v.doctype AND v2.docname = v.docname) \
             ORDER BY doctype, docname"
        )))
        .await?;
    let mut tips = Vec::with_capacity(rows.len());
    for row in &rows {
        tips.push(VersionTip {
            doctype: row.str("doctype").unwrap_or_default(),
            docname: row.str("docname").unwrap_or_default(),
            version: u32::try_from(row.i64("version").unwrap_or(0)).unwrap_or(u32::MAX),
            hash: row.opt_str("hash").unwrap_or_default(),
        });
    }
    Ok(tips)
}

pub fn tips_digest(tips: &[VersionTip]) -> Result<String> {
    let mut sorted: Vec<VersionTip> = tips.to_vec();
    sorted.sort_by(|a, b| {
        a.doctype
            .cmp(&b.doctype)
            .then_with(|| a.docname.cmp(&b.docname))
    });
    let json = serde_json::to_string(&sorted)?;
    let digest = ring::digest::digest(&ring::digest::SHA256, json.as_bytes());
    Ok(hex_lower(digest.as_ref()))
}

pub fn key_id(key_pkcs8: &[u8]) -> Result<String> {
    let kp = key_pair(key_pkcs8)?;
    let digest = ring::digest::digest(&ring::digest::SHA256, kp.public_key().as_ref());
    Ok(hex_lower(digest.as_ref()))
}

pub fn public_key_base64(key_pkcs8: &[u8]) -> Result<String> {
    let kp = key_pair(key_pkcs8)?;
    Ok(general_purpose::STANDARD.encode(kp.public_key().as_ref()))
}

pub fn sign_anchor(key_pkcs8: &[u8], digest: &str) -> Result<(String, String)> {
    let kp = key_pair(key_pkcs8)?;
    let signature = kp.sign(digest.as_bytes());
    let signature_b64 = general_purpose::STANDARD.encode(signature.as_ref());
    let kid = key_id(key_pkcs8)?;
    Ok((signature_b64, kid))
}

pub fn verify_anchor(public_key_b64: &str, digest: &str, signature_b64: &str) -> Result<bool> {
    let pk_bytes = general_purpose::STANDARD
        .decode(public_key_b64)
        .map_err(|e| Error::Validation(ValidationError::Invalid(e.to_string())))?;
    let sig_bytes = general_purpose::STANDARD
        .decode(signature_b64)
        .map_err(|e| Error::Validation(ValidationError::Invalid(e.to_string())))?;
    let pk = ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, &pk_bytes);
    match pk.verify(digest.as_bytes(), &sig_bytes) {
        Ok(()) => Ok(true),
        Err(_) => Ok(false),
    }
}

pub async fn append_anchor(path: &Path, record: &VersionAnchor) -> Result<()> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .await?;
    file.write_all((serde_json::to_string(record)? + "\n").as_bytes())
        .await?;
    file.sync_all().await?;
    Ok(())
}

pub async fn read_last_anchor(path: &Path) -> Result<Option<VersionAnchor>> {
    if !path.exists() {
        return Ok(None);
    }
    let content = tokio::fs::read_to_string(path).await?;
    let mut last: Option<VersionAnchor> = None;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        last = Some(serde_json::from_str(trimmed)?);
    }
    Ok(last)
}

pub async fn anchor_version_log(db: &Db, key_pkcs8: &[u8], path: &Path) -> Result<VersionAnchor> {
    // A fresh site has no `tab_version` yet; anchoring it is still meaningful
    // (the digest of the empty set) and must not fail on a missing table.
    crate::versioning::VersionManager::with_db(db.clone())
        .init()
        .await?;
    let tips = collect_tips(db).await?;
    let digest = tips_digest(&tips)?;
    let (signature, key_id_hex) = sign_anchor(key_pkcs8, &digest)?;
    let record = VersionAnchor {
        generated_at: Utc::now().to_rfc3339(),
        tip_count: tips.len() as u64,
        digest,
        key_id: key_id_hex,
        signature,
    };
    append_anchor(path, &record).await?;
    Ok(record)
}

pub async fn verify_version_log(
    db: &Db,
    record: &VersionAnchor,
    public_key_b64: &str,
) -> Result<bool> {
    crate::versioning::VersionManager::with_db(db.clone())
        .init()
        .await?;
    let tips = collect_tips(db).await?;
    let digest = tips_digest(&tips)?;
    if digest != record.digest {
        return Ok(false);
    }
    verify_anchor(public_key_b64, &record.digest, &record.signature)
}

fn key_pair(input: &[u8]) -> Result<ring::signature::Ed25519KeyPair> {
    let der = pkcs8_der(input)?;
    ring::signature::Ed25519KeyPair::from_pkcs8(&der).map_err(|e| {
        Error::Validation(ValidationError::Invalid(format!(
            "invalid pkcs8 key: {e:?}"
        )))
    })
}

fn pkcs8_der(input: &[u8]) -> Result<Vec<u8>> {
    if input.starts_with(b"-----BEGIN") {
        let mut b64 = String::new();
        for line in input.split(|&b| b == b'\n') {
            let trimmed = line.trim_ascii();
            if trimmed.is_empty() || trimmed.starts_with(b"-----") {
                continue;
            }
            let s = std::str::from_utf8(trimmed)
                .map_err(|e| Error::Validation(ValidationError::Invalid(e.to_string())))?;
            b64.push_str(s);
        }
        general_purpose::STANDARD
            .decode(&b64)
            .map_err(|e| Error::Validation(ValidationError::Invalid(e.to_string())))
    } else {
        Ok(input.to_vec())
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::rand::SystemRandom;
    use ring::signature::Ed25519KeyPair;

    async fn db() -> Db {
        ferris_db::memory_db().await.unwrap()
    }

    #[tokio::test]
    async fn roundtrip_sign_verify() {
        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let pkcs8 = pkcs8.as_ref();
        let digest = "abc123digest";
        let (sig, kid) = sign_anchor(pkcs8, digest).unwrap();
        let pub_b64 = public_key_base64(pkcs8).unwrap();
        assert!(verify_anchor(&pub_b64, digest, &sig).unwrap());
        assert!(!verify_anchor(&pub_b64, "different", &sig).unwrap());
        assert_eq!(kid, key_id(pkcs8).unwrap());
    }

    #[tokio::test]
    async fn ndjson_append_read() {
        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let pkcs8 = pkcs8.as_ref();
        let db = db().await;
        crate::versioning::VersionManager::with_db(db.clone())
            .init()
            .await
            .unwrap();
        let path = std::env::temp_dir().join(format!("anchor-{}.ndjson", uuid::Uuid::new_v4()));
        let rec = anchor_version_log(&db, pkcs8, &path).await.unwrap();
        let last = read_last_anchor(&path).await.unwrap().unwrap();
        assert_eq!(last.generated_at, rec.generated_at);
        assert_eq!(last.tip_count, rec.tip_count);
        assert_eq!(last.digest, rec.digest);
        assert_eq!(last.key_id, rec.key_id);
        assert_eq!(last.signature, rec.signature);
        let _ = tokio::fs::remove_file(&path).await;
    }

    #[tokio::test]
    async fn pem_accepted() {
        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let b64 = general_purpose::STANDARD.encode(pkcs8.as_ref());
        let pem = format!(
            "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
            b64
        );
        let digest = "hello";
        let (sig, _) = sign_anchor(pem.as_bytes(), digest).unwrap();
        let pub_b64 = public_key_base64(pkcs8.as_ref()).unwrap();
        assert!(verify_anchor(&pub_b64, digest, &sig).unwrap());
    }
}
