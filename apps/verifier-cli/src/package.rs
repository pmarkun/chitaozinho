use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, anyhow, bail, ensure};
use chitaozinho_protocol::{
    ATTESTATION_DOMAIN, CAPTURE_CLOSE_DOMAIN, ENTRY_DOMAIN, KEY_CERTIFICATE_DOMAIN,
    KEY_REVOCATION_LIST_DOMAIN, MANIFEST_DOMAIN, PACKAGE_INDEX_DOMAIN, PROOF_BUNDLE_INDEX_DOMAIN,
    RECEIPT_DOMAIN, base64url_decode, canonical_bytes, parse_strict_json, sha256_identifier,
    sign_canonical, verify_canonical,
};
use ed25519_dalek::SigningKey;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use walkdir::WalkDir;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

const PACKAGE_INDEX_PATH: &str = "package-index.json";
const PACKAGE_INDEX_SIGNATURE_PATH: &str = "signatures/package-index.server.sig";
const MANIFEST_PATH: &str = "capture-manifest.json";
const MANIFEST_SIGNATURE_PATH: &str = "signatures/capture-manifest.server.sig";
const PUBLIC_KEYS_PATH: &str = "signatures/public-keys.json";
const ENTRIES_PATH: &str = "chain/entries.jsonl";
const RECEIPTS_PATH: &str = "chain/receipts.jsonl";
const PROOF_BUNDLE_INDEX_PATH: &str = "proof-bundle-index.json";
const PROOF_BUNDLE_INDEX_SIGNATURE_PATH: &str = "signatures/proof-bundle-index.server.sig";
const ATTESTATIONS_PATH: &str = "attestations.jsonl";
const MAX_ENTRIES: usize = 10_000;
const MAX_FILE_SIZE: u64 = 2 * 1024 * 1024 * 1024;
const MAX_TOTAL_SIZE: u64 = 5 * 1024 * 1024 * 1024;
const MAX_COMPRESSION_RATIO: u64 = 1_000;
const MAX_METADATA_FILE_SIZE: u64 = 16 * 1024 * 1024;

fn rfc3339_seconds(timestamp: Timestamp) -> String {
    format!("{timestamp:.0}")
}

#[derive(Debug)]
pub struct PackResult {
    pub package_path: PathBuf,
    pub hash_path: PathBuf,
    pub sha256: String,
}

#[derive(Debug, Serialize)]
pub struct VerificationReport {
    pub result: &'static str,
    pub session_id: String,
    pub members_verified: usize,
    pub checks: Vec<&'static str>,
    pub temporal_proof: &'static str,
    pub attestations_verified: usize,
    pub trust_mode: &'static str,
}

pub fn write_html_report(report: &VerificationReport, path: &Path) -> Result<()> {
    let checks = report
        .checks
        .iter()
        .map(|check| format!("<li><code>{}</code>: válido</li>", escape_html(check)))
        .collect::<String>();
    let html = format!(
        concat!(
            "<!doctype html><html lang=\"pt-BR\"><meta charset=\"utf-8\">",
            "<title>Verificação Chitãozinho</title>",
            "<h1>Relatório de verificação</h1>",
            "<dl><dt>Resultado</dt><dd>{}</dd>",
            "<dt>Sessão</dt><dd><code>{}</code></dd>",
            "<dt>Membros verificados</dt><dd>{}</dd>",
            "<dt>Prova temporal</dt><dd>{}</dd>",
            "<dt>Attestations verificadas</dt><dd>{}</dd>",
            "<dt>Modo de confiança</dt><dd>{}</dd></dl>",
            "<h2>Verificações</h2><ul>{}</ul>",
            "<h2>Limitações</h2>",
            "<p>Este pacote demonstra a integridade e a rastreabilidade técnica ",
            "dos artefatos a partir do momento em que foram processados pelo sistema.</p>",
            "<p>O relatório não comprova autoria, veracidade material ou validade jurídica definitiva.</p>",
            "</html>"
        ),
        escape_html(result_label(report.result)),
        escape_html(&report.session_id),
        report.members_verified,
        escape_html(report.temporal_proof),
        report.attestations_verified,
        escape_html(report.trust_mode),
        checks
    );
    if let Some(parent) = path.parent().filter(|value| !value.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, html)?;
    Ok(())
}

fn result_label(result: &str) -> &str {
    match result {
        "integral" => "íntegro",
        "integral_but_incomplete" => "íntegro, mas incompleto",
        "invalid" => "inválido",
        _ => "não verificável",
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PackageIndex {
    schema_version: String,
    session_id: String,
    created_at: String,
    members: Vec<PackageMember>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PackageMember {
    path: String,
    size: u64,
    media_type: String,
    sha256: String,
}

#[derive(Debug, Deserialize)]
struct PublicKeys {
    schema_version: String,
    server: PublicKeyRecord,
    client: PublicKeyRecord,
}

#[derive(Debug, Deserialize)]
struct PublicKeyRecord {
    key_id: String,
    algorithm: String,
    public_key_hex: String,
    certificate_path: Option<String>,
    revocation_list_path: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyCertificate {
    document: serde_json::Value,
    signature_hex: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyRevocationList {
    document: KeyRevocationDocument,
    signature_hex: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyRevocationDocument {
    schema_version: String,
    issuer_key_id: String,
    sequence: u64,
    issued_at: String,
    revoked_keys: Vec<RevokedKey>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RevokedKey {
    key_id: String,
    revoked_at: String,
    reason: String,
}

#[derive(Debug, Deserialize)]
struct CaptureManifest {
    schema_version: String,
    session_id: String,
    status: String,
    artifacts: Vec<ManifestArtifact>,
    chain: ManifestChain,
    capture_close: CaptureCloseReference,
}

#[derive(Debug, Deserialize)]
struct ManifestChain {
    first_hash: String,
    last_hash: String,
    entry_count: u64,
    root_hash: String,
}

#[derive(Debug, Deserialize)]
struct ManifestArtifact {
    artifact_id: String,
    path: String,
    size: u64,
    status: String,
    artifact_hash: Option<String>,
    reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CaptureCloseReference {
    path: String,
    client_signature_path: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CaptureCloseStatement {
    protocol_version: String,
    session_id: String,
    session_root: String,
    last_entry_hash: String,
    entry_count: u64,
    artifacts: Vec<CaptureCloseArtifact>,
    known_gaps: Vec<String>,
    client_key_id: String,
    client_public_key: String,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct CaptureCloseArtifact {
    artifact_id: String,
    path: String,
    size: u64,
    status: String,
    artifact_hash: Option<String>,
    reason: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ChainRecord {
    entry: serde_json::Value,
    entry_hash: String,
    signature_hex: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ReceiptRecord {
    receipt: serde_json::Value,
    receipt_hash: String,
    signature_hex: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ProofBundleIndex {
    schema_version: String,
    session_id: String,
    manifest_hash: String,
    created_at: String,
    members: Vec<ProofBundleMember>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ProofBundleMember {
    path: String,
    size: u64,
    sha256: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AttestationRecord {
    document: serde_json::Value,
    document_hash: String,
    signature_hex: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MerkleProofDocument {
    schema_version: String,
    algorithm: String,
    manifest_hash: String,
    salt_hex: String,
    root_hash: String,
    steps: Vec<MerkleProofStep>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MerkleProofStep {
    side: String,
    hash: String,
}

pub fn pack(source: &Path, output: &Path, server_seed: &[u8; 32]) -> Result<PackResult> {
    ensure!(source.is_dir(), "source is not a directory");
    ensure!(
        !output.exists(),
        "output already exists: {}",
        output.display()
    );

    let temporary = tempfile::tempdir().context("create package staging directory")?;
    copy_source(source, temporary.path())?;

    let manifest_path = temporary.path().join(MANIFEST_PATH);
    let manifest_bytes = fs::read(&manifest_path)
        .with_context(|| format!("read required {}", manifest_path.display()))?;
    let manifest: CaptureManifest = serde_json::from_value(parse_strict_json(&manifest_bytes)?)
        .context("parse capture manifest")?;
    validate_manifest_header(&manifest)?;

    let public_keys_path = temporary.path().join(PUBLIC_KEYS_PATH);
    let public_keys: PublicKeys = read_json(&public_keys_path)?;
    validate_public_keys(&public_keys)?;
    let expected_server_key = SigningKey::from_bytes(server_seed)
        .verifying_key()
        .to_bytes();
    ensure!(
        decode_array::<32>(&public_keys.server.public_key_hex, "server public key")?
            == expected_server_key,
        "server seed does not match public-keys.json"
    );

    let canonical_manifest: serde_json::Value =
        parse_strict_json(&manifest_bytes).context("parse manifest for signing")?;
    let manifest_signature = sign_canonical(MANIFEST_DOMAIN, &canonical_manifest, server_seed)?;
    write_hex_file(
        &temporary.path().join(MANIFEST_SIGNATURE_PATH),
        &manifest_signature,
    )?;
    verify_manifest_artifacts(temporary.path(), &manifest)?;
    let entries = verify_chain(temporary.path(), &manifest, &public_keys)?;
    verify_receipts(temporary.path(), &entries, &public_keys)?;
    verify_capture_close(temporary.path(), &manifest, &public_keys)?;

    let members = collect_members(
        temporary.path(),
        &[PACKAGE_INDEX_PATH, PACKAGE_INDEX_SIGNATURE_PATH],
    )?;
    let package_index = PackageIndex {
        schema_version: "0.1.0".to_owned(),
        session_id: manifest.session_id.clone(),
        created_at: rfc3339_seconds(Timestamp::now()),
        members,
    };
    let package_index_bytes = canonical_bytes(&package_index)?;
    fs::write(
        temporary.path().join(PACKAGE_INDEX_PATH),
        &package_index_bytes,
    )?;
    let index_signature = sign_canonical(PACKAGE_INDEX_DOMAIN, &package_index, server_seed)?;
    write_hex_file(
        &temporary.path().join(PACKAGE_INDEX_SIGNATURE_PATH),
        &index_signature,
    )?;

    if let Some(parent) = output.parent().filter(|path| !path.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    create_zip(temporary.path(), output)?;
    let sha256 = hash_file(output)?;
    let hash_path = hash_path_for(output);
    fs::write(&hash_path, format!("{sha256}  {}\n", file_name(output)?))?;

    Ok(PackResult {
        package_path: output.to_path_buf(),
        hash_path,
        sha256,
    })
}

#[cfg(test)]
pub fn verify(package_path: &Path, trusted_server_key: &[u8; 32]) -> Result<VerificationReport> {
    verify_with_trust_anchor(package_path, &TrustAnchor::Operational(*trusted_server_key))
}

#[cfg(test)]
pub fn verify_with_proof_bundle_and_trust(
    package_path: &Path,
    proof_bundle_path: &Path,
    trusted_server_key: &[u8; 32],
    tsa_ca_bundle: Option<&Path>,
    tsa_crl_bundle: Option<&Path>,
) -> Result<VerificationReport> {
    verify_with_proof_bundle_and_trust_anchor(
        package_path,
        proof_bundle_path,
        &TrustAnchor::Operational(*trusted_server_key),
        tsa_ca_bundle,
        tsa_crl_bundle,
    )
}

pub enum TrustAnchor {
    Operational([u8; 32]),
    Root {
        public_key: [u8; 32],
        revocation_list: Option<PathBuf>,
    },
}

pub fn verify_with_trust_anchor(
    package_path: &Path,
    trust_anchor: &TrustAnchor,
) -> Result<VerificationReport> {
    verify_internal(package_path, None, trust_anchor)
}

pub fn verify_with_proof_bundle_and_trust_anchor(
    package_path: &Path,
    proof_bundle_path: &Path,
    trust_anchor: &TrustAnchor,
    tsa_ca_bundle: Option<&Path>,
    tsa_crl_bundle: Option<&Path>,
) -> Result<VerificationReport> {
    verify_internal(
        package_path,
        Some((
            proof_bundle_path,
            TimestampTrust {
                ca_bundle: tsa_ca_bundle,
                crl_bundle: tsa_crl_bundle,
            },
        )),
        trust_anchor,
    )
}

fn verify_internal(
    package_path: &Path,
    proof_bundle: Option<(&Path, TimestampTrust<'_>)>,
    trust_anchor: &TrustAnchor,
) -> Result<VerificationReport> {
    ensure!(package_path.is_file(), "package does not exist");
    let extracted = extract_safely(package_path)?;

    let index_path = extracted.path().join(PACKAGE_INDEX_PATH);
    let package_index: PackageIndex = read_json(&index_path)?;
    ensure!(
        package_index.schema_version == "0.1.0",
        "unsupported package index schema"
    );
    let public_keys: PublicKeys = read_json(&extracted.path().join(PUBLIC_KEYS_PATH))?;
    validate_public_keys(&public_keys)?;
    let packaged_server_key =
        decode_array::<32>(&public_keys.server.public_key_hex, "server public key")?;
    let trust_mode = validate_trust_anchor(
        extracted.path(),
        &public_keys.server,
        &packaged_server_key,
        &package_index.created_at,
        trust_anchor,
    )?;
    let index_signature =
        read_hex_array::<64>(&extracted.path().join(PACKAGE_INDEX_SIGNATURE_PATH))?;
    verify_canonical(
        PACKAGE_INDEX_DOMAIN,
        &package_index,
        &index_signature,
        &packaged_server_key,
    )
    .context("invalid package index signature")?;

    verify_members(extracted.path(), &package_index)?;

    let manifest_path = extracted.path().join(MANIFEST_PATH);
    let manifest_value: serde_json::Value = read_json(&manifest_path)?;
    let manifest: CaptureManifest = read_json(&manifest_path)?;
    validate_manifest_header(&manifest)?;
    ensure!(
        manifest.session_id == package_index.session_id,
        "session id differs between manifest and package index"
    );
    let manifest_signature = read_hex_array::<64>(&extracted.path().join(MANIFEST_SIGNATURE_PATH))?;
    verify_canonical(
        MANIFEST_DOMAIN,
        &manifest_value,
        &manifest_signature,
        &packaged_server_key,
    )
    .context("invalid capture manifest signature")?;

    verify_manifest_artifacts(extracted.path(), &manifest)?;
    let entries = verify_chain(extracted.path(), &manifest, &public_keys)?;
    let hash_only = verify_receipts(extracted.path(), &entries, &public_keys)?;
    verify_capture_close(extracted.path(), &manifest, &public_keys)?;
    let manifest_hash = sha256_identifier(&canonical_bytes(&manifest_value)?);
    let proof_result = proof_bundle
        .map(|(path, trust)| {
            verify_proof_bundle(
                path,
                &manifest.session_id,
                &manifest_hash,
                &packaged_server_key,
                trust,
            )
        })
        .transpose()?;

    Ok(VerificationReport {
        result: if manifest.status == "complete" {
            "integral"
        } else {
            "integral_but_incomplete"
        },
        session_id: manifest.session_id,
        members_verified: package_index.members.len(),
        temporal_proof: proof_result
            .as_ref()
            .map_or("not_provided", |result| result.temporal_status),
        attestations_verified: proof_result
            .as_ref()
            .map_or(0, |result| result.attestations_verified),
        trust_mode,
        checks: vec![
            "safe_zip_structure",
            "package_index_signature",
            "member_hashes",
            "manifest_signature",
            "artifact_hashes",
            "entry_chain",
            "receipt_chain",
            match hash_only {
                Some(true) => "hash_only_custody",
                Some(false) => "remote_custody_receipts",
                None => "no_artifact_custody_receipts",
            },
            "capture_close_signature",
            if proof_result.is_some() {
                "external_proof_bundle"
            } else {
                "external_proofs_not_provided"
            },
        ],
    })
}

struct ProofVerification {
    temporal_status: &'static str,
    attestations_verified: usize,
}

#[derive(Clone, Copy)]
struct TimestampTrust<'a> {
    ca_bundle: Option<&'a Path>,
    crl_bundle: Option<&'a Path>,
}

fn verify_proof_bundle(
    bundle_path: &Path,
    expected_session_id: &str,
    expected_manifest_hash: &str,
    trusted_server_key: &[u8; 32],
    timestamp_trust: TimestampTrust<'_>,
) -> Result<ProofVerification> {
    ensure!(bundle_path.is_file(), "proof bundle does not exist");
    let extracted = extract_safely(bundle_path)?;
    let index: ProofBundleIndex = read_json(&extracted.path().join(PROOF_BUNDLE_INDEX_PATH))?;
    ensure!(
        index.schema_version == "0.1.0",
        "unsupported proof bundle schema"
    );
    ensure!(
        index.session_id == expected_session_id,
        "proof bundle session id mismatch"
    );
    ensure!(
        index.manifest_hash == expected_manifest_hash,
        "proof bundle manifest hash mismatch"
    );
    ensure!(
        !index.created_at.is_empty(),
        "proof bundle created_at is empty"
    );
    let signature =
        read_hex_array::<64>(&extracted.path().join(PROOF_BUNDLE_INDEX_SIGNATURE_PATH))?;
    verify_canonical(
        PROOF_BUNDLE_INDEX_DOMAIN,
        &index,
        &signature,
        trusted_server_key,
    )
    .context("invalid proof bundle index signature")?;
    verify_proof_bundle_members(extracted.path(), &index)?;

    let records: Vec<AttestationRecord> =
        read_json_lines(&extracted.path().join(ATTESTATIONS_PATH))?;
    ensure!(!records.is_empty(), "proof bundle has no attestations");
    let mut previous: Option<String> = None;
    let mut temporal_status = "not_requested";
    for (sequence, record) in records.iter().enumerate() {
        ensure!(
            json_string(&record.document, "manifest_hash")? == expected_manifest_hash,
            "attestation manifest hash mismatch at sequence {sequence}"
        );
        match (&previous, record.document.get("previous_attestation_hash")) {
            (None, Some(serde_json::Value::Null)) => {}
            (Some(expected), Some(serde_json::Value::String(actual))) if expected == actual => {}
            _ => bail!("attestation chain mismatch at sequence {sequence}"),
        }
        let actual_hash = sha256_identifier(&canonical_bytes(&record.document)?);
        ensure!(
            record.document_hash == actual_hash,
            "attestation hash mismatch at sequence {sequence}"
        );
        let attestation_signature =
            decode_array::<64>(&record.signature_hex, "attestation signature")?;
        verify_canonical(
            ATTESTATION_DOMAIN,
            &record.document,
            &attestation_signature,
            trusted_server_key,
        )
        .with_context(|| format!("invalid attestation signature at sequence {sequence}"))?;
        verify_attestation_proofs(extracted.path(), &record.document, timestamp_trust)?;
        temporal_status = merge_temporal_status(temporal_status, &record.document)?;
        previous = Some(record.document_hash.clone());
    }
    Ok(ProofVerification {
        temporal_status,
        attestations_verified: records.len(),
    })
}

fn validate_manifest_header(manifest: &CaptureManifest) -> Result<()> {
    ensure!(
        manifest.schema_version == "0.1.0",
        "unsupported manifest schema"
    );
    ensure!(
        matches!(manifest.status.as_str(), "complete" | "incomplete"),
        "invalid capture status"
    );
    Ok(())
}

fn validate_public_keys(keys: &PublicKeys) -> Result<()> {
    ensure!(keys.schema_version == "0.1.0", "unsupported key schema");
    ensure!(
        keys.server.algorithm == "Ed25519" && keys.client.algorithm == "Ed25519",
        "unsupported public key algorithm"
    );
    ensure!(
        !keys.server.key_id.is_empty() && !keys.client.key_id.is_empty(),
        "key id cannot be empty"
    );
    Ok(())
}

fn validate_trust_anchor(
    root: &Path,
    server: &PublicKeyRecord,
    packaged_server_key: &[u8; 32],
    signed_at: &str,
    trust_anchor: &TrustAnchor,
) -> Result<&'static str> {
    match trust_anchor {
        TrustAnchor::Operational(trusted_key) => {
            ensure!(
                packaged_server_key == trusted_key,
                "packaged server key is not the trusted operational key"
            );
            Ok("custom_operational_key")
        }
        TrustAnchor::Root {
            public_key: root_key,
            revocation_list,
        } => {
            let certificate_path = server
                .certificate_path
                .as_deref()
                .ok_or_else(|| anyhow!("root trust requires an operational key certificate"))?;
            let certificate: KeyCertificate = read_json(&checked_join(root, certificate_path)?)?;
            ensure!(
                json_string(&certificate.document, "schema_version")? == "0.1.0"
                    && json_string(&certificate.document, "algorithm")? == "Ed25519"
                    && json_string(&certificate.document, "purpose")? == "server_signing",
                "unsupported operational key certificate"
            );
            ensure!(
                json_string(&certificate.document, "key_id")? == server.key_id
                    && json_string(&certificate.document, "public_key_hex")?
                        == server.public_key_hex,
                "operational key certificate does not match packaged key"
            );
            ensure!(
                !json_string(&certificate.document, "issuer_key_id")?.is_empty(),
                "operational key certificate issuer is empty"
            );
            let signature =
                decode_array::<64>(&certificate.signature_hex, "key certificate signature")?;
            verify_canonical(
                KEY_CERTIFICATE_DOMAIN,
                &certificate.document,
                &signature,
                root_key,
            )
            .context("invalid root signature on operational key certificate")?;
            let package_time = signed_at
                .parse::<Timestamp>()
                .context("package index created_at is invalid")?;
            let valid_from = json_string(&certificate.document, "valid_from")?
                .parse::<Timestamp>()
                .context("certificate valid_from is invalid")?;
            let valid_until = json_string(&certificate.document, "valid_until")?
                .parse::<Timestamp>()
                .context("certificate valid_until is invalid")?;
            ensure!(
                package_time >= valid_from && package_time <= valid_until,
                "operational key certificate was not valid when package was signed"
            );
            let packaged_revocation_path = server
                .revocation_list_path
                .as_deref()
                .ok_or_else(|| anyhow!("root trust requires a signed key revocation list"))?;
            let revocation_path = match revocation_list {
                Some(path) => path.clone(),
                None => checked_join(root, packaged_revocation_path)?,
            };
            let revocations: KeyRevocationList = read_json(&revocation_path)?;
            ensure!(
                revocations.document.schema_version == "0.1.0"
                    && revocations.document.issuer_key_id
                        == json_string(&certificate.document, "issuer_key_id")?,
                "key revocation list issuer does not match certificate issuer"
            );
            let revocation_signature =
                decode_array::<64>(&revocations.signature_hex, "key revocation list signature")?;
            verify_canonical(
                KEY_REVOCATION_LIST_DOMAIN,
                &revocations.document,
                &revocation_signature,
                root_key,
            )
            .context("invalid root signature on key revocation list")?;
            let issued_at = revocations
                .document
                .issued_at
                .parse::<Timestamp>()
                .context("key revocation list issued_at is invalid")?;
            for revoked in &revocations.document.revoked_keys {
                ensure!(
                    !revoked.key_id.is_empty() && !revoked.reason.is_empty(),
                    "invalid revoked key record"
                );
                let revoked_at = revoked
                    .revoked_at
                    .parse::<Timestamp>()
                    .context("revoked_at is invalid")?;
                ensure!(
                    revoked_at <= issued_at,
                    "revocation occurs after list issue time"
                );
                ensure!(
                    revoked.key_id != server.key_id || revoked_at > package_time,
                    "operational key was revoked when package was signed"
                );
            }
            Ok("offline_root_delegation")
        }
    }
}

fn verify_capture_close(
    root: &Path,
    manifest: &CaptureManifest,
    public_keys: &PublicKeys,
) -> Result<()> {
    let close_path = checked_join(root, &manifest.capture_close.path)?;
    let signature_path = checked_join(root, &manifest.capture_close.client_signature_path)?;
    let close_value: serde_json::Value = read_json(&close_path)?;
    let close: CaptureCloseStatement = read_json(&close_path)?;
    let public_key = decode_array::<32>(&public_keys.client.public_key_hex, "client public key")?;
    ensure!(
        close.protocol_version == "0.1.0",
        "unsupported capture close protocol"
    );
    ensure!(
        close.session_id == manifest.session_id,
        "capture close session id mismatch"
    );
    ensure!(
        close.session_root == manifest.chain.root_hash
            && close.last_entry_hash == manifest.chain.last_hash
            && close.entry_count == manifest.chain.entry_count,
        "capture close does not match manifest chain"
    );
    let expected_artifacts = manifest
        .artifacts
        .iter()
        .map(|artifact| CaptureCloseArtifact {
            artifact_id: artifact.artifact_id.clone(),
            path: artifact.path.clone(),
            size: artifact.size,
            status: artifact.status.clone(),
            artifact_hash: artifact.artifact_hash.clone(),
            reason: artifact.reason.clone(),
        })
        .collect::<Vec<_>>();
    ensure!(
        close.artifacts == expected_artifacts,
        "capture close artifacts do not match manifest"
    );
    ensure!(
        close.client_key_id == public_keys.client.key_id,
        "capture close client key id does not match packaged key"
    );
    ensure!(
        base64url_decode(&close.client_public_key)? == public_key,
        "capture close client public key does not match packaged key"
    );
    ensure!(
        close.known_gaps.iter().all(|gap| !gap.trim().is_empty()),
        "capture close contains an empty known gap"
    );
    ensure!(
        manifest.status != "complete"
            || (close.known_gaps.is_empty()
                && manifest
                    .artifacts
                    .iter()
                    .all(|artifact| artifact.status == "captured")),
        "complete capture contradicts known gaps or unavailable artifacts"
    );
    let signature = read_hex_array::<64>(&signature_path)?;
    verify_canonical(CAPTURE_CLOSE_DOMAIN, &close_value, &signature, &public_key)
        .context("invalid capture close signature")
}

fn verify_chain(
    root: &Path,
    manifest: &CaptureManifest,
    public_keys: &PublicKeys,
) -> Result<BTreeMap<u64, ChainRecord>> {
    let records: Vec<ChainRecord> = read_json_lines(&root.join(ENTRIES_PATH))?;
    ensure!(
        records.len() as u64 == manifest.chain.entry_count,
        "entry count differs from manifest"
    );
    ensure!(!records.is_empty(), "entry chain is empty");
    let client_key = decode_array::<32>(&public_keys.client.public_key_hex, "client public key")?;
    let mut previous: Option<String> = None;
    let mut by_sequence = BTreeMap::new();
    for (index, record) in records.iter().enumerate() {
        let sequence = json_u64(&record.entry, "sequence")?;
        ensure!(sequence == index as u64, "entry sequence has a gap");
        ensure!(
            json_string(&record.entry, "session_id")? == manifest.session_id,
            "entry session id mismatch"
        );
        match (&previous, record.entry.get("previous_entry_hash")) {
            (None, Some(serde_json::Value::Null)) => {}
            (Some(expected), Some(serde_json::Value::String(actual))) if expected == actual => {}
            _ => bail!("entry previous hash mismatch at sequence {sequence}"),
        }
        let actual_hash = sha256_identifier(&canonical_bytes(&record.entry)?);
        ensure!(
            record.entry_hash == actual_hash,
            "entry hash mismatch at sequence {sequence}"
        );
        let signature = decode_array::<64>(&record.signature_hex, "entry signature")?;
        verify_canonical(ENTRY_DOMAIN, &record.entry, &signature, &client_key)
            .with_context(|| format!("invalid entry signature at sequence {sequence}"))?;
        ensure!(
            by_sequence.insert(sequence, record.clone()).is_none(),
            "duplicate entry sequence"
        );
        previous = Some(record.entry_hash.clone());
    }
    let first = &records[0].entry_hash;
    let last = &records[records.len() - 1].entry_hash;
    ensure!(
        manifest.chain.first_hash == *first
            && manifest.chain.last_hash == *last
            && manifest.chain.root_hash == *last,
        "manifest chain hashes do not match entries"
    );
    Ok(by_sequence)
}

fn verify_receipts(
    root: &Path,
    entries: &BTreeMap<u64, ChainRecord>,
    public_keys: &PublicKeys,
) -> Result<Option<bool>> {
    let records: Vec<ReceiptRecord> = read_json_lines(&root.join(RECEIPTS_PATH))?;
    let server_key = decode_array::<32>(&public_keys.server.public_key_hex, "server public key")?;
    let mut previous: Option<String> = None;
    let mut seen = BTreeSet::new();
    let mut previous_sequence = None;
    let mut custody_mode = None;
    for record in records {
        let version = json_string(&record.receipt, "protocol_version")?;
        let custody = json_string(&record.receipt, "persistence_state")?;
        ensure!(
            (version == "0.2.0" && custody == "hash_registered")
                || (version == "0.1.0"
                    && matches!(custody, "durable_staging" | "stored" | "locked")),
            "unsupported receipt custody mode"
        );
        let sequence = json_u64(&record.receipt, "sequence")?;
        let entry_hash = json_string(&record.receipt, "entry_hash")?;
        ensure!(
            entries
                .get(&sequence)
                .map(|entry| entry.entry_hash.as_str())
                == Some(entry_hash),
            "receipt references unknown entry"
        );
        let entry = &entries[&sequence].entry;
        ensure!(
            record.receipt.get("session_id") == entry.get("session_id"),
            "receipt session mismatch"
        );
        ensure!(
            previous_sequence.is_none_or(|last| sequence > last),
            "receipt sequence duplicated or out of order"
        );
        previous_sequence = Some(sequence);
        seen.insert(sequence);
        for field in ["artifact_id", "part_number", "part_hash"] {
            ensure!(
                record
                    .receipt
                    .get(field)
                    .unwrap_or(&serde_json::Value::Null)
                    == entry.get(field).unwrap_or(&serde_json::Value::Null),
                "receipt binding mismatch: {field}"
            );
        }
        let mode = custody == "hash_registered";
        ensure!(
            custody_mode.is_none_or(|previous| previous == mode),
            "mixed receipt custody modes"
        );
        custody_mode = Some(mode);
        match (&previous, record.receipt.get("previous_receipt_hash")) {
            (None, Some(serde_json::Value::Null)) => {}
            (Some(expected), Some(serde_json::Value::String(actual))) if expected == actual => {}
            _ => bail!("receipt previous hash mismatch at sequence {sequence}"),
        }
        let actual_hash = sha256_identifier(&canonical_bytes(&record.receipt)?);
        ensure!(
            record.receipt_hash == actual_hash,
            "receipt hash mismatch at sequence {sequence}"
        );
        let signature = decode_array::<64>(&record.signature_hex, "receipt signature")?;
        verify_canonical(RECEIPT_DOMAIN, &record.receipt, &signature, &server_key)
            .with_context(|| format!("invalid receipt signature at sequence {sequence}"))?;
        previous = Some(record.receipt_hash);
    }
    for (sequence, entry) in entries {
        ensure!(
            entry
                .entry
                .get("entry_type")
                .and_then(serde_json::Value::as_str)
                != Some("artifact_part")
                || seen.contains(sequence),
            "missing required part receipt at sequence {sequence}"
        );
    }
    Ok(custody_mode)
}

fn verify_manifest_artifacts(root: &Path, manifest: &CaptureManifest) -> Result<()> {
    for artifact in &manifest.artifacts {
        if artifact.status != "captured" {
            ensure!(
                artifact.artifact_hash.is_none(),
                "unavailable artifact cannot claim a hash"
            );
            continue;
        }
        let path = checked_join(root, &artifact.path)?;
        let metadata = fs::metadata(&path)
            .with_context(|| format!("missing captured artifact {}", artifact.path))?;
        ensure!(
            metadata.len() == artifact.size,
            "artifact size mismatch: {}",
            artifact.path
        );
        let actual_hash = hash_file(&path)?;
        ensure!(
            artifact.artifact_hash.as_deref() == Some(actual_hash.as_str()),
            "artifact hash mismatch: {}",
            artifact.path
        );
    }
    Ok(())
}

fn verify_members(root: &Path, index: &PackageIndex) -> Result<()> {
    let mut expected = BTreeMap::new();
    for member in &index.members {
        ensure!(
            expected.insert(member.path.as_str(), member).is_none(),
            "duplicate member in package index: {}",
            member.path
        );
    }
    let actual = collect_relative_files(root)?
        .into_iter()
        .filter(|path| path != PACKAGE_INDEX_PATH && path != PACKAGE_INDEX_SIGNATURE_PATH)
        .collect::<BTreeSet<_>>();
    let expected_paths = expected
        .keys()
        .map(|path| (*path).to_owned())
        .collect::<BTreeSet<_>>();
    ensure!(
        actual == expected_paths,
        "package members differ from signed index"
    );
    for (path, member) in expected {
        let full_path = checked_join(root, path)?;
        let metadata = fs::metadata(&full_path)?;
        ensure!(
            metadata.len() == member.size,
            "member size mismatch: {path}"
        );
        ensure!(
            hash_file(&full_path)? == member.sha256,
            "member hash mismatch: {path}"
        );
        ensure!(!member.media_type.is_empty(), "member media type is empty");
    }
    Ok(())
}

fn verify_proof_bundle_members(root: &Path, index: &ProofBundleIndex) -> Result<()> {
    let mut expected = BTreeMap::new();
    for member in &index.members {
        ensure!(
            expected.insert(member.path.as_str(), member).is_none(),
            "duplicate proof bundle member: {}",
            member.path
        );
    }
    let actual = collect_relative_files(root)?
        .into_iter()
        .filter(|path| path != PROOF_BUNDLE_INDEX_PATH && path != PROOF_BUNDLE_INDEX_SIGNATURE_PATH)
        .collect::<BTreeSet<_>>();
    let expected_paths = expected
        .keys()
        .map(|path| (*path).to_owned())
        .collect::<BTreeSet<_>>();
    ensure!(
        actual == expected_paths,
        "proof bundle members differ from signed index"
    );
    for (path, member) in expected {
        let full_path = checked_join(root, path)?;
        ensure!(
            fs::metadata(&full_path)?.len() == member.size,
            "proof member size mismatch: {path}"
        );
        ensure!(
            hash_file(&full_path)? == member.sha256,
            "proof member hash mismatch: {path}"
        );
    }
    Ok(())
}

fn verify_attestation_proofs(
    root: &Path,
    document: &serde_json::Value,
    timestamp_trust: TimestampTrust<'_>,
) -> Result<()> {
    if let Some(timestamp) = document.get("timestamp") {
        let request_path = json_string(timestamp, "request_path")?;
        verify_timestamp_query(
            &checked_join(root, request_path)?,
            json_string(document, "manifest_hash")?,
        )?;
        if json_string(document, "timestamp_status")? == "valid" {
            verify_timestamp_response(root, timestamp, timestamp_trust)?;
        }
    }
    if let Some(blockchain) = document.get("blockchain") {
        let merkle_path = json_string(blockchain, "merkle_proof_path")?;
        let proof: MerkleProofDocument = read_json(&checked_join(root, merkle_path)?)?;
        verify_merkle_document(&proof, json_string(document, "manifest_hash")?)?;
        if let Some(complement_path) = blockchain
            .get("ots_complement_path")
            .and_then(serde_json::Value::as_str)
        {
            let complement = checked_join(root, complement_path)?;
            ensure!(
                hash_file(&complement)? == json_string(blockchain, "ots_complement_hash")?,
                "OpenTimestamps complement hash mismatch"
            );
        }
        if let Some(ots_path) = blockchain
            .get("ots_proof_path")
            .and_then(serde_json::Value::as_str)
        {
            let original = checked_join(root, ots_path)?;
            let selected = blockchain
                .get("ots_complement_path")
                .and_then(serde_json::Value::as_str)
                .map(|path| checked_join(root, path))
                .transpose()?
                .unwrap_or(original);
            verify_ots_document(
                &proof.root_hash,
                &selected,
                json_string(document, "blockchain_status")?,
            )?;
        }
    }
    Ok(())
}

fn verify_timestamp_response(
    root: &Path,
    timestamp: &serde_json::Value,
    trust: TimestampTrust<'_>,
) -> Result<()> {
    let request = checked_join(root, json_string(timestamp, "request_path")?)?;
    let response = checked_join(root, json_string(timestamp, "response_path")?)?;
    let chain = checked_join(root, json_string(timestamp, "chain_path")?)?;
    let gen_time = json_string(timestamp, "gen_time")?;
    let policy = json_string(timestamp, "policy")?;
    let ca_bundle = trust
        .ca_bundle
        .ok_or_else(|| anyhow!("valid RFC 3161 proof requires --tsa-ca-bundle"))?;
    let crl_bundle = trust
        .crl_bundle
        .ok_or_else(|| anyhow!("valid RFC 3161 proof requires --tsa-crl-bundle"))?;
    let temporary = tempfile::tempdir().context("create RFC 3161 trust directory")?;
    let combined_trust = temporary.path().join("trust.pem");
    let mut trust_bytes = fs::read(ca_bundle).context("read TSA CA bundle")?;
    trust_bytes.push(b'\n');
    trust_bytes.extend(fs::read(crl_bundle).context("read TSA CRL bundle")?);
    fs::write(&combined_trust, trust_bytes)?;
    let verification = Command::new("openssl")
        .args(["ts", "-verify", "-queryfile"])
        .arg(&request)
        .args(["-in"])
        .arg(&response)
        .args(["-CAfile"])
        .arg(&combined_trust)
        .args(["-untrusted"])
        .arg(&chain)
        .args(["-purpose", "timestampsign", "-crl_check_all"])
        .output()
        .context("run RFC 3161 response verification")?;
    ensure!(
        verification.status.success(),
        "RFC 3161 response verification failed: {}",
        String::from_utf8_lossy(&verification.stderr)
    );
    let inspection = Command::new("openssl")
        .args(["ts", "-reply", "-in"])
        .arg(&response)
        .arg("-text")
        .output()
        .context("inspect RFC 3161 response")?;
    ensure!(inspection.status.success(), "invalid RFC 3161 response");
    let text = String::from_utf8_lossy(&inspection.stdout);
    ensure!(
        text.lines()
            .any(|line| line.trim() == format!("Policy OID: {policy}")),
        "RFC 3161 policy differs from attestation"
    );
    let parsed_time = gen_time
        .parse::<Timestamp>()
        .context("attested RFC 3161 genTime is invalid")?
        .strftime("%b %e %H:%M:%S %Y GMT")
        .to_string();
    ensure!(
        text.lines()
            .any(|line| line.trim() == format!("Time stamp: {parsed_time}")),
        "RFC 3161 genTime differs from attestation"
    );
    Ok(())
}

fn verify_ots_document(root_hash: &str, proof_path: &Path, status: &str) -> Result<()> {
    let root_digest = decode_sha256_identifier(root_hash)?;
    let temporary = tempfile::tempdir().context("create OpenTimestamps verification directory")?;
    let root_file = temporary.path().join("root.bin");
    fs::write(&root_file, root_digest)?;
    match status {
        "pending_confirmation" | "submitted" | "bitcoin_attestation_available" => {
            let output = run_ots(&["info"], Some(proof_path), None)
                .context("run OpenTimestamps proof inspection")?;
            ensure!(
                output.status.success(),
                "invalid OpenTimestamps proof: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let text = format!(
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            ensure!(
                text.contains("PendingAttestation")
                    || text.contains("BitcoinBlockHeaderAttestation"),
                "OpenTimestamps proof has no recognized attestation"
            );
        }
        "confirmed" => {
            let output = run_ots(&["verify", "-f"], Some(&root_file), Some(proof_path))
                .context("run OpenTimestamps verification")?;
            ensure!(
                output.status.success(),
                "OpenTimestamps confirmation is invalid: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        "not_submitted" => {}
        "verification_failed" => bail!("attestation records an invalid OpenTimestamps proof"),
        other => bail!("unsupported blockchain status: {other}"),
    }
    Ok(())
}

fn run_ots(
    arguments: &[&str],
    first_path: Option<&Path>,
    second_path: Option<&Path>,
) -> io::Result<std::process::Output> {
    let mut direct = Command::new("ots");
    direct.args(arguments);
    if let Some(path) = first_path {
        direct.arg(path);
    }
    if let Some(path) = second_path {
        direct.arg(path);
    }
    match direct.output() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let mut fallback = Command::new("uv");
            fallback.args(["run", "ots"]).args(arguments);
            if let Some(path) = first_path {
                fallback.arg(path);
            }
            if let Some(path) = second_path {
                fallback.arg(path);
            }
            fallback.output()
        }
        result => result,
    }
}

fn verify_timestamp_query(path: &Path, expected_manifest_hash: &str) -> Result<()> {
    let output = Command::new("openssl")
        .args(["ts", "-query", "-in"])
        .arg(path)
        .arg("-text")
        .output()
        .context("run openssl timestamp query inspection")?;
    ensure!(
        output.status.success(),
        "invalid RFC 3161 timestamp query: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let normalized = String::from_utf8_lossy(&output.stdout)
        .chars()
        .filter(|character| character.is_ascii_hexdigit())
        .collect::<String>()
        .to_lowercase();
    ensure!(
        normalized.contains(expected_manifest_hash.trim_start_matches("sha256:")),
        "RFC 3161 query digest differs from manifest"
    );
    Ok(())
}

fn verify_merkle_document(proof: &MerkleProofDocument, expected_manifest_hash: &str) -> Result<()> {
    ensure!(
        proof.schema_version == "0.1.0" && proof.algorithm == "sha256-domain-separated-v1",
        "unsupported Merkle proof"
    );
    ensure!(
        proof.manifest_hash == expected_manifest_hash,
        "Merkle proof manifest hash mismatch"
    );
    let salt = decode_array::<32>(&proof.salt_hex, "Merkle salt")?;
    let manifest_digest = decode_sha256_identifier(&proof.manifest_hash)?;
    let mut leaf_hasher = Sha256::new();
    leaf_hasher.update([0_u8]);
    leaf_hasher.update(salt);
    leaf_hasher.update(manifest_digest);
    let mut current: [u8; 32] = leaf_hasher.finalize().into();
    for step in &proof.steps {
        let sibling = decode_sha256_identifier(&step.hash)?;
        let mut branch_hasher = Sha256::new();
        branch_hasher.update([1_u8]);
        match step.side.as_str() {
            "left" => {
                branch_hasher.update(sibling);
                branch_hasher.update(current);
            }
            "right" => {
                branch_hasher.update(current);
                branch_hasher.update(sibling);
            }
            _ => bail!("invalid Merkle proof side"),
        }
        current = branch_hasher.finalize().into();
    }
    ensure!(
        format!("sha256:{}", hex::encode(current)) == proof.root_hash,
        "Merkle proof root mismatch"
    );
    Ok(())
}

fn decode_sha256_identifier(value: &str) -> Result<[u8; 32]> {
    let digest = value
        .strip_prefix("sha256:")
        .ok_or_else(|| anyhow!("invalid SHA-256 identifier"))?;
    decode_array::<32>(digest, "SHA-256 digest")
}

fn merge_temporal_status(
    current: &'static str,
    document: &serde_json::Value,
) -> Result<&'static str> {
    let timestamp = json_string(document, "timestamp_status")?;
    let blockchain = json_string(document, "blockchain_status")?;
    if timestamp == "invalid" || blockchain == "verification_failed" {
        bail!("attestation records an invalid external proof");
    }
    if timestamp == "failed" {
        return Ok(if current == "not_requested" {
            "external_service_failed"
        } else {
            current
        });
    }
    if blockchain == "confirmed" {
        return Ok("confirmed");
    }
    if timestamp == "valid" {
        return Ok(if current == "confirmed" {
            "confirmed"
        } else {
            "timestamp_valid"
        });
    }
    if timestamp == "pending"
        || blockchain == "pending_confirmation"
        || blockchain == "bitcoin_attestation_available"
    {
        return Ok(match current {
            "confirmed" => "confirmed",
            "timestamp_valid" => "timestamp_valid",
            _ => "pending",
        });
    }
    Ok(current)
}

fn extract_safely(package_path: &Path) -> Result<TempDir> {
    let temporary = tempfile::tempdir().context("create verifier temporary directory")?;
    let file = File::open(package_path)?;
    let mut archive = ZipArchive::new(BufReader::new(file)).context("open ZIP package")?;
    ensure!(
        archive.len() <= MAX_ENTRIES,
        "package exceeds maximum entry count"
    );

    let mut names = BTreeSet::new();
    let mut total_size = 0_u64;
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        let name = entry
            .name()
            .context("invalid ZIP member name")?
            .into_owned();
        ensure!(names.insert(name.clone()), "duplicate ZIP member: {name}");
        ensure!(!entry.is_dir(), "directory ZIP entries are not allowed");
        ensure!(
            is_safe_relative_path(Path::new(&name)),
            "unsafe ZIP path: {name}"
        );
        if let Some(mode) = entry.unix_mode() {
            ensure!(
                mode & 0o170000 != 0o120000,
                "symlink is not allowed: {name}"
            );
        }
        ensure!(
            entry.size() <= MAX_FILE_SIZE,
            "ZIP member is too large: {name}"
        );
        if entry.compressed_size() > 0 {
            ensure!(
                entry.size()
                    <= entry
                        .compressed_size()
                        .saturating_mul(MAX_COMPRESSION_RATIO),
                "suspicious compression ratio: {name}"
            );
        }
        total_size = total_size
            .checked_add(entry.size())
            .ok_or_else(|| anyhow!("ZIP size overflow"))?;
        ensure!(
            total_size <= MAX_TOTAL_SIZE,
            "package exceeds maximum expanded size"
        );

        let target = checked_join(temporary.path(), &name)?;
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut output = BufWriter::new(File::create(&target)?);
        let copied = io::copy(&mut entry.by_ref().take(MAX_FILE_SIZE + 1), &mut output)?;
        ensure!(
            copied == entry.size(),
            "ZIP member size changed while reading"
        );
        output.flush()?;
    }
    Ok(temporary)
}

fn copy_source(source: &Path, target: &Path) -> Result<()> {
    for entry in WalkDir::new(source).follow_links(false) {
        let entry = entry?;
        if entry.file_type().is_symlink() {
            bail!("source symlink is not allowed: {}", entry.path().display());
        }
        if !entry.file_type().is_file() {
            continue;
        }
        let relative = entry.path().strip_prefix(source)?;
        ensure!(is_safe_relative_path(relative), "unsafe source path");
        let destination = target.join(relative);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(entry.path(), destination)?;
    }
    Ok(())
}

fn collect_members(root: &Path, excluded: &[&str]) -> Result<Vec<PackageMember>> {
    let excluded = excluded.iter().copied().collect::<BTreeSet<_>>();
    collect_relative_files(root)?
        .into_iter()
        .filter(|path| !excluded.contains(path.as_str()))
        .map(|path| {
            let full_path = checked_join(root, &path)?;
            let metadata = fs::metadata(&full_path)?;
            Ok(PackageMember {
                media_type: mime_guess::from_path(&path)
                    .first_or_octet_stream()
                    .essence_str()
                    .to_owned(),
                path,
                size: metadata.len(),
                sha256: hash_file(&full_path)?,
            })
        })
        .collect()
}

fn collect_relative_files(root: &Path) -> Result<Vec<String>> {
    let mut files = Vec::new();
    for entry in WalkDir::new(root).follow_links(false) {
        let entry = entry?;
        if entry.file_type().is_symlink() {
            bail!("symlink is not allowed: {}", entry.path().display());
        }
        if entry.file_type().is_file() {
            let relative = entry.path().strip_prefix(root)?;
            ensure!(is_safe_relative_path(relative), "unsafe package path");
            files.push(path_to_package_name(relative)?);
        }
    }
    files.sort();
    Ok(files)
}

fn create_zip(root: &Path, output: &Path) -> Result<()> {
    let file = File::create(output)?;
    let mut writer = ZipWriter::new(BufWriter::new(file));
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .unix_permissions(0o644);
    for relative in collect_relative_files(root)? {
        writer.start_file(&relative, options)?;
        let mut input = BufReader::new(File::open(checked_join(root, &relative)?)?);
        io::copy(&mut input, &mut writer)?;
    }
    writer.finish()?;
    Ok(())
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T> {
    ensure!(
        fs::metadata(path)?.len() <= MAX_METADATA_FILE_SIZE,
        "JSON metadata file is too large: {}",
        path.display()
    );
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    serde_json::from_value(parse_strict_json(&bytes)?)
        .with_context(|| format!("parse {}", path.display()))
}

fn read_json_lines<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Vec<T>> {
    ensure!(
        fs::metadata(path)?.len() <= MAX_METADATA_FILE_SIZE,
        "JSONL metadata file is too large: {}",
        path.display()
    );
    let reader =
        BufReader::new(File::open(path).with_context(|| format!("read {}", path.display()))?);
    reader
        .lines()
        .enumerate()
        .map(|(index, line)| {
            let line = line?;
            ensure!(!line.trim().is_empty(), "blank JSONL line at {}", index + 1);
            serde_json::from_value(parse_strict_json(line.as_bytes())?)
                .with_context(|| format!("parse {} line {}", path.display(), index + 1))
        })
        .collect()
}

fn json_u64(value: &serde_json::Value, field: &str) -> Result<u64> {
    value
        .get(field)
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| anyhow!("missing or invalid {field}"))
}

fn json_string<'a>(value: &'a serde_json::Value, field: &str) -> Result<&'a str> {
    value
        .get(field)
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| anyhow!("missing or invalid {field}"))
}

fn write_hex_file(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, format!("{}\n", hex::encode(bytes)))?;
    Ok(())
}

fn read_hex_array<const N: usize>(path: &Path) -> Result<[u8; N]> {
    let value =
        fs::read_to_string(path).with_context(|| format!("read signature {}", path.display()))?;
    decode_array(value.trim(), "signature")
}

pub fn decode_array<const N: usize>(value: &str, label: &str) -> Result<[u8; N]> {
    let bytes = hex::decode(value).with_context(|| format!("invalid {label} hexadecimal"))?;
    bytes
        .try_into()
        .map_err(|_| anyhow!("{label} must contain {N} bytes"))
}

fn hash_file(path: &Path) -> Result<String> {
    let mut reader = BufReader::new(File::open(path)?);
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("sha256:{}", hex::encode(hasher.finalize())))
}

fn hash_path_for(package_path: &Path) -> PathBuf {
    let mut value = package_path.as_os_str().to_owned();
    value.push(".sha256");
    PathBuf::from(value)
}

fn file_name(path: &Path) -> Result<&str> {
    path.file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| anyhow!("output path has no UTF-8 filename"))
}

fn checked_join(root: &Path, relative: &str) -> Result<PathBuf> {
    let path = Path::new(relative);
    ensure!(
        is_safe_relative_path(path),
        "unsafe package path: {relative}"
    );
    Ok(root.join(path))
}

fn is_safe_relative_path(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && !path.is_absolute()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

fn path_to_package_name(path: &Path) -> Result<String> {
    let parts = path
        .components()
        .map(|component| match component {
            Component::Normal(value) => value
                .to_str()
                .map(ToOwned::to_owned)
                .ok_or_else(|| anyhow!("package path is not UTF-8")),
            _ => Err(anyhow!("unsafe package path")),
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(parts.join("/"))
}

fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use chitaozinho_protocol::{CAPTURE_CLOSE_DOMAIN, sha256_identifier, sign_canonical};
    use serde_json::json;

    #[test]
    fn dates_preserve_rfc3339_utc_and_openssl_formatting() {
        let time = "2026-09-02T03:04:05.987654321+03:00"
            .parse::<Timestamp>()
            .unwrap();
        assert_eq!(rfc3339_seconds(time), "2026-09-02T00:04:05Z");
        assert_eq!(
            time.strftime("%b %e %H:%M:%S %Y GMT").to_string(),
            "Sep  2 00:04:05 2026 GMT"
        );
        assert_eq!(
            time,
            "2026-09-02T00:04:05.987654321Z"
                .parse::<Timestamp>()
                .unwrap()
        );
        assert!("2026-09-02T00:04:05".parse::<Timestamp>().is_err());
    }

    #[test]
    fn path_validation_rejects_unsafe_names() {
        assert!(is_safe_relative_path(Path::new("capture/video.webm")));
        assert!(!is_safe_relative_path(Path::new("../secret")));
        assert!(!is_safe_relative_path(Path::new("/absolute")));
        assert!(!is_safe_relative_path(Path::new("capture/../secret")));
        assert!(!is_safe_relative_path(Path::new("")));
    }

    #[test]
    fn decoder_checks_size() {
        assert!(decode_array::<2>("aabb", "test").is_ok());
        assert!(decode_array::<2>("aa", "test").is_err());
        assert!(decode_array::<2>("not-hex", "test").is_err());
    }

    #[test]
    fn html_report_escapes_untrusted_session_id() {
        let temporary = tempfile::tempdir().unwrap();
        let report_path = temporary.path().join("report.html");
        let report = VerificationReport {
            result: "integral",
            session_id: "<script>alert(1)</script>".to_owned(),
            members_verified: 1,
            checks: vec!["member_hashes"],
            temporal_proof: "not_provided",
            attestations_verified: 0,
            trust_mode: "custom_operational_key",
        };
        write_html_report(&report, &report_path).unwrap();
        let html = fs::read_to_string(report_path).unwrap();
        assert!(!html.contains("<script>"));
        assert!(html.contains("&lt;script&gt;"));
        assert!(html.contains("íntegro"));
        assert!(html.contains("não comprova autoria"));
    }

    #[test]
    fn package_round_trip_preserves_source() {
        let temporary = tempfile::tempdir().unwrap();
        let source = temporary.path().join("source");
        let package_path = temporary.path().join("evidence.zip");
        let seed = [7_u8; 32];
        let public_key = SigningKey::from_bytes(&seed).verifying_key().to_bytes();
        create_fixture(&source, &seed, &public_key);

        let result = pack(&source, &package_path, &seed).unwrap();
        assert!(result.package_path.is_file());
        assert!(result.hash_path.is_file());
        assert!(!source.join(PACKAGE_INDEX_PATH).exists());
        assert!(!source.join(MANIFEST_SIGNATURE_PATH).exists());

        let report = verify(&package_path, &public_key).unwrap();
        assert_eq!(report.result, "integral");
        assert_eq!(report.session_id, "session-test");
        assert!(report.members_verified >= 5);
    }

    #[test]
    fn verifies_operational_key_delegated_by_offline_root() {
        let temporary = tempfile::tempdir().unwrap();
        let source = temporary.path().join("source");
        let package_path = temporary.path().join("evidence.zip");
        let operational_seed = [19_u8; 32];
        let root_seed = [20_u8; 32];
        let operational_key = SigningKey::from_bytes(&operational_seed)
            .verifying_key()
            .to_bytes();
        let root_key = SigningKey::from_bytes(&root_seed)
            .verifying_key()
            .to_bytes();
        create_fixture(&source, &operational_seed, &operational_key);
        let now = Timestamp::now();
        let certificate_document = json!({
            "schema_version": "0.1.0",
            "key_id": "server-test",
            "algorithm": "Ed25519",
            "public_key_hex": hex::encode(operational_key),
            "purpose": "server_signing",
            "issuer_key_id": "root-test",
            "valid_from": rfc3339_seconds(now - jiff::SignedDuration::from_hours(24)),
            "valid_until": rfc3339_seconds(now + jiff::SignedDuration::from_hours(90 * 24))
        });
        let certificate = json!({
            "signature_hex": hex::encode(
                sign_canonical(
                    KEY_CERTIFICATE_DOMAIN,
                    &certificate_document,
                    &root_seed
                ).unwrap()
            ),
            "document": certificate_document
        });
        let certificate_path = "signatures/server-key-certificate.json";
        fs::write(
            source.join(certificate_path),
            canonical_bytes(&certificate).unwrap(),
        )
        .unwrap();
        let revocations_path = "signatures/server-key-revocations.json";
        let revocations_document = json!({
            "schema_version": "0.1.0",
            "issuer_key_id": "root-test",
            "sequence": 0,
            "issued_at": rfc3339_seconds(now),
            "revoked_keys": []
        });
        let revocations = json!({
            "signature_hex": hex::encode(
                sign_canonical(
                    KEY_REVOCATION_LIST_DOMAIN,
                    &revocations_document,
                    &root_seed
                ).unwrap()
            ),
            "document": revocations_document
        });
        fs::write(
            source.join(revocations_path),
            canonical_bytes(&revocations).unwrap(),
        )
        .unwrap();
        let mut keys: serde_json::Value = read_json(&source.join(PUBLIC_KEYS_PATH)).unwrap();
        keys["server"]["certificate_path"] = json!(certificate_path);
        keys["server"]["revocation_list_path"] = json!(revocations_path);
        fs::write(
            source.join(PUBLIC_KEYS_PATH),
            canonical_bytes(&keys).unwrap(),
        )
        .unwrap();
        pack(&source, &package_path, &operational_seed).unwrap();

        let root_trust = || TrustAnchor::Root {
            public_key: root_key,
            revocation_list: None,
        };
        let report = verify_with_trust_anchor(&package_path, &root_trust()).unwrap();
        assert_eq!(report.trust_mode, "offline_root_delegation");
        assert!(
            verify_with_trust_anchor(
                &package_path,
                &TrustAnchor::Root {
                    public_key: [0_u8; 32],
                    revocation_list: None,
                }
            )
            .unwrap_err()
            .to_string()
            .contains("invalid root signature")
        );

        let revoked_package_path = temporary.path().join("revoked.zip");
        let revoked_document = json!({
            "schema_version": "0.1.0",
            "issuer_key_id": "root-test",
            "sequence": 1,
            "issued_at": rfc3339_seconds(now),
            "revoked_keys": [{
                "key_id": "server-test",
                "revoked_at": rfc3339_seconds(now - jiff::SignedDuration::from_hours(1)),
                "reason": "compromise"
            }]
        });
        let revoked = json!({
            "signature_hex": hex::encode(
                sign_canonical(
                    KEY_REVOCATION_LIST_DOMAIN,
                    &revoked_document,
                    &root_seed
                ).unwrap()
            ),
            "document": revoked_document
        });
        let external_revocations_path = temporary.path().join("latest-revocations.json");
        fs::write(
            &external_revocations_path,
            canonical_bytes(&revoked).unwrap(),
        )
        .unwrap();
        let external_error = verify_with_trust_anchor(
            &package_path,
            &TrustAnchor::Root {
                public_key: root_key,
                revocation_list: Some(external_revocations_path),
            },
        )
        .unwrap_err()
        .to_string();
        assert!(
            external_error.contains("operational key was revoked"),
            "{external_error}"
        );
        fs::write(
            source.join(revocations_path),
            canonical_bytes(&revoked).unwrap(),
        )
        .unwrap();
        pack(&source, &revoked_package_path, &operational_seed).unwrap();
        let error = verify_with_trust_anchor(&revoked_package_path, &root_trust())
            .unwrap_err()
            .to_string();
        assert!(error.contains("operational key was revoked"), "{error}");
    }

    #[test]
    fn verifies_signed_attestation_chain_and_merkle_proof_bundle() {
        let temporary = tempfile::tempdir().unwrap();
        let source = temporary.path().join("source");
        let package_path = temporary.path().join("evidence.zip");
        let proof_bundle_path = temporary.path().join("proofs.zip");
        let seed = [17_u8; 32];
        let public_key = SigningKey::from_bytes(&seed).verifying_key().to_bytes();
        create_fixture(&source, &seed, &public_key);
        pack(&source, &package_path, &seed).unwrap();
        create_proof_bundle_fixture(&source, &proof_bundle_path, &seed, false);

        let report = verify_with_proof_bundle_and_trust(
            &package_path,
            &proof_bundle_path,
            &public_key,
            None,
            None,
        )
        .unwrap();
        assert_eq!(report.attestations_verified, 1);
        assert_eq!(report.temporal_proof, "not_requested");
        assert!(report.checks.contains(&"external_proof_bundle"));
    }

    #[test]
    fn rejects_invalid_merkle_proof_in_signed_bundle() {
        let temporary = tempfile::tempdir().unwrap();
        let source = temporary.path().join("source");
        let package_path = temporary.path().join("evidence.zip");
        let proof_bundle_path = temporary.path().join("proofs.zip");
        let seed = [18_u8; 32];
        let public_key = SigningKey::from_bytes(&seed).verifying_key().to_bytes();
        create_fixture(&source, &seed, &public_key);
        pack(&source, &package_path, &seed).unwrap();
        create_proof_bundle_fixture(&source, &proof_bundle_path, &seed, true);

        let error = verify_with_proof_bundle_and_trust(
            &package_path,
            &proof_bundle_path,
            &public_key,
            None,
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("Merkle proof root mismatch"), "{error}");
    }

    #[test]
    fn detects_single_byte_artifact_change() {
        let temporary = tempfile::tempdir().unwrap();
        let source = temporary.path().join("source");
        let package_path = temporary.path().join("evidence.zip");
        let tampered_path = temporary.path().join("tampered.zip");
        let seed = [8_u8; 32];
        let public_key = SigningKey::from_bytes(&seed).verifying_key().to_bytes();
        create_fixture(&source, &seed, &public_key);
        pack(&source, &package_path, &seed).unwrap();
        rewrite_zip(
            &package_path,
            &tampered_path,
            Some("capture/recording.webm"),
        );

        let error = verify(&tampered_path, &public_key).unwrap_err().to_string();
        assert!(error.contains("member hash mismatch"), "{error}");
    }

    #[test]
    fn detects_screenshot_and_manifest_changes() {
        let temporary = tempfile::tempdir().unwrap();
        let source = temporary.path().join("source");
        let package_path = temporary.path().join("evidence.zip");
        let screenshot_path = temporary.path().join("screenshot-tampered.zip");
        let manifest_path = temporary.path().join("manifest-tampered.zip");
        let seed = [27_u8; 32];
        let public_key = SigningKey::from_bytes(&seed).verifying_key().to_bytes();
        create_fixture(&source, &seed, &public_key);
        pack(&source, &package_path, &seed).unwrap();

        rewrite_zip(
            &package_path,
            &screenshot_path,
            Some("capture/screenshot.png"),
        );
        let screenshot_error = verify(&screenshot_path, &public_key)
            .unwrap_err()
            .to_string();
        assert!(
            screenshot_error.contains("mismatch: capture/screenshot.png"),
            "{screenshot_error}"
        );

        rewrite_zip(&package_path, &manifest_path, Some(MANIFEST_PATH));
        let manifest_error = verify(&manifest_path, &public_key).unwrap_err().to_string();
        assert!(
            manifest_error.contains("mismatch: capture-manifest.json"),
            "{manifest_error}"
        );
    }

    #[test]
    fn rejects_wrong_trust_key_and_signature_domain() {
        let temporary = tempfile::tempdir().unwrap();
        let source = temporary.path().join("source");
        let package_path = temporary.path().join("evidence.zip");
        let invalid_path = temporary.path().join("invalid.zip");
        let seed = [28_u8; 32];
        let public_key = SigningKey::from_bytes(&seed).verifying_key().to_bytes();
        create_fixture(&source, &seed, &public_key);
        pack(&source, &package_path, &seed).unwrap();

        let trust_error = verify(&package_path, &[0_u8; 32]).unwrap_err().to_string();
        assert!(
            trust_error.contains("packaged server key is not the trusted operational key"),
            "{trust_error}"
        );

        let mut record: ChainRecord = read_json_lines(&source.join(ENTRIES_PATH))
            .unwrap()
            .remove(0);
        record.signature_hex =
            hex::encode(sign_canonical(RECEIPT_DOMAIN, &record.entry, &seed).unwrap());
        write_json_lines(&source.join(ENTRIES_PATH), &[record.clone()]);
        let domain_error = pack(&source, &invalid_path, &seed).unwrap_err().to_string();
        assert!(
            domain_error.contains("invalid entry signature"),
            "{domain_error}"
        );

        record.signature_hex = "00".repeat(64);
        write_json_lines(&source.join(ENTRIES_PATH), &[record]);
        let signature_error = pack(&source, &invalid_path, &seed).unwrap_err().to_string();
        assert!(
            signature_error.contains("invalid entry signature"),
            "{signature_error}"
        );
    }

    #[test]
    fn rejects_unknown_schema_algorithm_and_mismatched_key_id() {
        let temporary = tempfile::tempdir().unwrap();
        let seed = [29_u8; 32];
        let public_key = SigningKey::from_bytes(&seed).verifying_key().to_bytes();

        let schema_source = temporary.path().join("schema-source");
        create_fixture(&schema_source, &seed, &public_key);
        let mut manifest: serde_json::Value =
            read_json(&schema_source.join(MANIFEST_PATH)).unwrap();
        manifest["schema_version"] = json!("9.0.0");
        fs::write(
            schema_source.join(MANIFEST_PATH),
            canonical_bytes(&manifest).unwrap(),
        )
        .unwrap();
        let schema_error = pack(&schema_source, &temporary.path().join("schema.zip"), &seed)
            .unwrap_err()
            .to_string();
        assert!(
            schema_error.contains("unsupported manifest schema"),
            "{schema_error}"
        );

        let algorithm_source = temporary.path().join("algorithm-source");
        create_fixture(&algorithm_source, &seed, &public_key);
        let mut keys: serde_json::Value =
            read_json(&algorithm_source.join(PUBLIC_KEYS_PATH)).unwrap();
        keys["client"]["algorithm"] = json!("unknown");
        fs::write(
            algorithm_source.join(PUBLIC_KEYS_PATH),
            canonical_bytes(&keys).unwrap(),
        )
        .unwrap();
        let algorithm_error = pack(
            &algorithm_source,
            &temporary.path().join("algorithm.zip"),
            &seed,
        )
        .unwrap_err()
        .to_string();
        assert!(
            algorithm_error.contains("unsupported public key algorithm"),
            "{algorithm_error}"
        );

        let key_source = temporary.path().join("key-source");
        create_fixture(&key_source, &seed, &public_key);
        let close_path = key_source.join("chain/capture-close.json");
        let mut close: serde_json::Value = read_json(&close_path).unwrap();
        close["client_key_id"] = json!("attacker-key");
        fs::write(&close_path, canonical_bytes(&close).unwrap()).unwrap();
        write_hex_file(
            &key_source.join("signatures/capture-close.client.sig"),
            &sign_canonical(CAPTURE_CLOSE_DOMAIN, &close, &seed).unwrap(),
        )
        .unwrap();
        let key_error = pack(&key_source, &temporary.path().join("key.zip"), &seed)
            .unwrap_err()
            .to_string();
        assert!(
            key_error.contains("client key id does not match packaged key"),
            "{key_error}"
        );
    }

    #[test]
    fn detects_removed_inserted_duplicated_and_reordered_entries() {
        let temporary = tempfile::tempdir().unwrap();
        let source = temporary.path().join("source");
        let seed = [30_u8; 32];
        let public_key = SigningKey::from_bytes(&seed).verifying_key().to_bytes();
        create_fixture(&source, &seed, &public_key);
        let first: ChainRecord = read_json_lines(&source.join(ENTRIES_PATH))
            .unwrap()
            .remove(0);
        let mut second = first.clone();
        second.entry["sequence"] = json!(1);
        second.entry["part_number"] = json!(1);
        second.entry["client_monotonic_time"] = json!(2);
        second.entry["previous_entry_hash"] = json!(first.entry_hash);
        second.entry_hash = sha256_identifier(&canonical_bytes(&second.entry).unwrap());
        second.signature_hex =
            hex::encode(sign_canonical(ENTRY_DOMAIN, &second.entry, &seed).unwrap());
        let mut manifest: CaptureManifest = read_json(&source.join(MANIFEST_PATH)).unwrap();
        manifest.chain.entry_count = 2;
        manifest.chain.first_hash = first.entry_hash.clone();
        manifest.chain.last_hash = second.entry_hash.clone();
        manifest.chain.root_hash = second.entry_hash.clone();
        let keys: PublicKeys = read_json(&source.join(PUBLIC_KEYS_PATH)).unwrap();

        write_json_lines(&source.join(ENTRIES_PATH), std::slice::from_ref(&second));
        assert!(
            verify_chain(&source, &manifest, &keys)
                .unwrap_err()
                .to_string()
                .contains("entry count differs")
        );

        write_json_lines(
            &source.join(ENTRIES_PATH),
            &[first.clone(), first.clone(), second.clone()],
        );
        assert!(
            verify_chain(&source, &manifest, &keys)
                .unwrap_err()
                .to_string()
                .contains("entry count differs")
        );

        write_json_lines(
            &source.join(ENTRIES_PATH),
            &[first.clone(), second.clone(), second.clone()],
        );
        assert!(
            verify_chain(&source, &manifest, &keys)
                .unwrap_err()
                .to_string()
                .contains("entry count differs")
        );

        write_json_lines(&source.join(ENTRIES_PATH), &[second, first]);
        assert!(
            verify_chain(&source, &manifest, &keys)
                .unwrap_err()
                .to_string()
                .contains("entry sequence has a gap")
        );
    }

    #[test]
    fn reports_pending_confirmed_and_invalid_external_proofs() {
        let pending = json!({
            "timestamp_status": "pending",
            "blockchain_status": "pending_confirmation"
        });
        let confirmed = json!({
            "timestamp_status": "valid",
            "blockchain_status": "confirmed"
        });
        let invalid = json!({
            "timestamp_status": "invalid",
            "blockchain_status": "verification_failed"
        });

        assert_eq!(
            merge_temporal_status("not_requested", &pending).unwrap(),
            "pending"
        );
        assert_eq!(
            merge_temporal_status("pending", &confirmed).unwrap(),
            "confirmed"
        );
        assert!(
            merge_temporal_status("not_requested", &invalid)
                .unwrap_err()
                .to_string()
                .contains("invalid external proof")
        );
    }

    #[test]
    fn rejects_missing_extra_compressed_and_deep_members() {
        let temporary = tempfile::tempdir().unwrap();
        let source = temporary.path().join("source");
        let package_path = temporary.path().join("evidence.zip");
        let missing_path = temporary.path().join("missing.zip");
        let extra_path = temporary.path().join("extra.zip");
        let seed = [31_u8; 32];
        let public_key = SigningKey::from_bytes(&seed).verifying_key().to_bytes();
        create_fixture(&source, &seed, &public_key);
        pack(&source, &package_path, &seed).unwrap();

        rewrite_zip_shape(&package_path, &missing_path, Some(MANIFEST_PATH), None);
        let missing_error = verify(&missing_path, &public_key).unwrap_err().to_string();
        assert!(
            missing_error.contains("package members differ from signed index"),
            "{missing_error}"
        );

        rewrite_zip_shape(
            &package_path,
            &extra_path,
            None,
            Some(("extra.bin", b"extra")),
        );
        let extra_error = verify(&extra_path, &public_key).unwrap_err().to_string();
        assert!(
            extra_error.contains("package members differ from signed index"),
            "{extra_error}"
        );

        let compressed_path = temporary.path().join("compressed.zip");
        let file = File::create(&compressed_path).unwrap();
        let mut writer = ZipWriter::new(file);
        writer
            .start_file(
                "compressed.bin",
                SimpleFileOptions::default().compression_method(CompressionMethod::Deflated),
            )
            .unwrap();
        writer.write_all(&vec![0_u8; 4 * 1024 * 1024]).unwrap();
        writer.finish().unwrap();
        let compressed_error = extract_safely(&compressed_path).unwrap_err().to_string();
        assert!(
            compressed_error.contains("suspicious compression ratio"),
            "{compressed_error}"
        );

        let deep_path = temporary.path().join("deep.json");
        fs::write(
            &deep_path,
            format!("{}0{}", "[".repeat(256), "]".repeat(256)),
        )
        .unwrap();
        let deep_error = format!(
            "{:#}",
            read_json::<serde_json::Value>(&deep_path).unwrap_err()
        );
        assert!(deep_error.contains("recursion limit"), "{deep_error}");
    }

    #[test]
    fn rejects_path_traversal_zip() {
        let temporary = tempfile::tempdir().unwrap();
        let package_path = temporary.path().join("unsafe.zip");
        let file = File::create(&package_path).unwrap();
        let mut writer = ZipWriter::new(file);
        writer
            .start_file("../escape", SimpleFileOptions::default())
            .unwrap();
        writer.write_all(b"unsafe").unwrap();
        writer.finish().unwrap();

        let error = verify(&package_path, &[0_u8; 32]).unwrap_err().to_string();
        assert!(error.contains("unsafe ZIP path"), "{error}");
        assert!(!temporary.path().join("escape").exists());

        let source = temporary.path().join("source");
        let seed = [32_u8; 32];
        let public_key = SigningKey::from_bytes(&seed).verifying_key().to_bytes();
        create_fixture(&source, &seed, &public_key);
        std::os::unix::fs::symlink(
            source.join("capture/recording.webm"),
            source.join("capture/link.webm"),
        )
        .unwrap();
        let symlink_error = pack(&source, &temporary.path().join("symlink.zip"), &seed)
            .unwrap_err()
            .to_string();
        assert!(
            symlink_error.contains("source symlink is not allowed"),
            "{symlink_error}"
        );
    }

    #[test]
    fn zip_builder_rejects_duplicate_members() {
        let temporary = tempfile::tempdir().unwrap();
        let package_path = temporary.path().join("duplicate.zip");
        let file = File::create(&package_path).unwrap();
        let mut writer = ZipWriter::new(file);
        writer
            .start_file("duplicate", SimpleFileOptions::default())
            .unwrap();
        writer.write_all(b"first").unwrap();
        let error = writer
            .start_file("duplicate", SimpleFileOptions::default())
            .unwrap_err()
            .to_string();
        assert!(error.contains("Duplicate filename"), "{error}");
    }

    #[test]
    fn packer_rejects_entry_sequence_gap() {
        let temporary = tempfile::tempdir().unwrap();
        let source = temporary.path().join("source");
        let package_path = temporary.path().join("evidence.zip");
        let seed = [9_u8; 32];
        let public_key = SigningKey::from_bytes(&seed).verifying_key().to_bytes();
        create_fixture(&source, &seed, &public_key);

        let mut record: ChainRecord = read_json_lines(&source.join(ENTRIES_PATH))
            .unwrap()
            .remove(0);
        record.entry["sequence"] = json!(1);
        record.entry_hash = sha256_identifier(&canonical_bytes(&record.entry).unwrap());
        record.signature_hex =
            hex::encode(sign_canonical(ENTRY_DOMAIN, &record.entry, &seed).unwrap());
        fs::write(
            source.join(ENTRIES_PATH),
            format!(
                "{}\n",
                String::from_utf8(canonical_bytes(&record).unwrap()).unwrap()
            ),
        )
        .unwrap();

        let error = pack(&source, &package_path, &seed).unwrap_err().to_string();
        assert!(error.contains("entry sequence has a gap"), "{error}");
    }

    // Adversarial regression guards, including correctly signed but inconsistent packages.
    // These cases assume a faulty/compromised producer, not a keyless ZIP editor.
    #[test]
    fn adversarial_audit_rejects_complete_with_signed_gap() {
        let temporary = tempfile::tempdir().unwrap();
        let source = temporary.path().join("source");
        let seed = [41_u8; 32];
        let key = SigningKey::from_bytes(&seed).verifying_key().to_bytes();
        create_fixture(&source, &seed, &key);
        let path = source.join("chain/capture-close.json");
        let mut close: serde_json::Value = read_json(&path).unwrap();
        close["known_gaps"] = json!(["Main DOM unavailable"]);
        fs::write(&path, canonical_bytes(&close).unwrap()).unwrap();
        write_hex_file(
            &source.join("signatures/capture-close.client.sig"),
            &sign_canonical(CAPTURE_CLOSE_DOMAIN, &close, &seed).unwrap(),
        )
        .unwrap();
        let output = temporary.path().join("gap.zip");
        assert!(pack(&source, &output, &seed).is_err());
        audit_pack_unchecked(&source, &output, &seed);
        assert!(
            verify(&output, &key)
                .unwrap_err()
                .to_string()
                .contains("complete capture contradicts")
        );
    }

    #[test]
    fn adversarial_audit_rejects_empty_receipts() {
        let temporary = tempfile::tempdir().unwrap();
        let source = temporary.path().join("source");
        let seed = [42_u8; 32];
        let key = SigningKey::from_bytes(&seed).verifying_key().to_bytes();
        create_fixture(&source, &seed, &key);
        fs::write(source.join(RECEIPTS_PATH), b"").unwrap();
        let output = temporary.path().join("no-receipts.zip");
        assert!(pack(&source, &output, &seed).is_err());
        audit_pack_unchecked(&source, &output, &seed);
        assert!(
            verify(&output, &key)
                .unwrap_err()
                .to_string()
                .contains("missing required part receipt")
        );
    }

    #[test]
    fn adversarial_audit_rejects_receipt_naming_another_session() {
        let temporary = tempfile::tempdir().unwrap();
        let source = temporary.path().join("source");
        let seed = [43_u8; 32];
        let key = SigningKey::from_bytes(&seed).verifying_key().to_bytes();
        create_fixture(&source, &seed, &key);
        let mut records: Vec<ReceiptRecord> = read_json_lines(&source.join(RECEIPTS_PATH)).unwrap();
        records[0].receipt["session_id"] = json!("foreign-session");
        records[0].receipt_hash = sha256_identifier(&canonical_bytes(&records[0].receipt).unwrap());
        records[0].signature_hex =
            hex::encode(sign_canonical(RECEIPT_DOMAIN, &records[0].receipt, &seed).unwrap());
        write_json_lines(&source.join(RECEIPTS_PATH), &records);
        let output = temporary.path().join("foreign-receipt.zip");
        assert!(pack(&source, &output, &seed).is_err());
        audit_pack_unchecked(&source, &output, &seed);
        assert!(
            verify(&output, &key)
                .unwrap_err()
                .to_string()
                .contains("receipt session mismatch")
        );
    }

    #[test]
    fn adversarial_audit_rejects_duplicate_index_json_key() {
        let temporary = tempfile::tempdir().unwrap();
        let source = temporary.path().join("source");
        let seed = [44_u8; 32];
        let key = SigningKey::from_bytes(&seed).verifying_key().to_bytes();
        create_fixture(&source, &seed, &key);
        let original = temporary.path().join("original.zip");
        pack(&source, &original, &seed).unwrap();
        let extracted = extract_safely(&original).unwrap();
        let index_path = extracted.path().join(PACKAGE_INDEX_PATH);
        let original_json = fs::read_to_string(&index_path).unwrap();
        fs::write(
            &index_path,
            format!(
                "{{\"session_id\":\"forged-first-value\",{}",
                &original_json[1..]
            ),
        )
        .unwrap();
        let altered = temporary.path().join("duplicate-key.zip");
        create_zip(extracted.path(), &altered).unwrap();
        let error = verify(&altered, &key).unwrap_err();
        assert!(format!("{error:#}").contains("duplicate JSON key"));
    }

    // Deliberately bypass producer validation to test the independent verifier.
    fn audit_pack_unchecked(source: &Path, output: &Path, seed: &[u8; 32]) {
        let manifest: serde_json::Value = read_json(&source.join(MANIFEST_PATH)).unwrap();
        write_hex_file(
            &source.join(MANIFEST_SIGNATURE_PATH),
            &sign_canonical(MANIFEST_DOMAIN, &manifest, seed).unwrap(),
        )
        .unwrap();
        let index = PackageIndex {
            schema_version: "0.1.0".to_owned(),
            session_id: "session-test".to_owned(),
            created_at: Timestamp::now().to_string(),
            members: collect_members(source, &[PACKAGE_INDEX_PATH, PACKAGE_INDEX_SIGNATURE_PATH])
                .unwrap(),
        };
        fs::write(
            source.join(PACKAGE_INDEX_PATH),
            canonical_bytes(&index).unwrap(),
        )
        .unwrap();
        write_hex_file(
            &source.join(PACKAGE_INDEX_SIGNATURE_PATH),
            &sign_canonical(PACKAGE_INDEX_DOMAIN, &index, seed).unwrap(),
        )
        .unwrap();
        create_zip(source, output).unwrap();
    }

    #[test]
    fn second_round_receipt_attacks() {
        let temporary = tempfile::tempdir().unwrap();
        let source = temporary.path().join("source");
        let seed = [45_u8; 32];
        let key = SigningKey::from_bytes(&seed).verifying_key().to_bytes();
        create_fixture(&source, &seed, &key);
        let template: ChainRecord = read_json_lines(&source.join(ENTRIES_PATH))
            .unwrap()
            .remove(0);
        let receipt_template: ReceiptRecord = read_json_lines(&source.join(RECEIPTS_PATH))
            .unwrap()
            .remove(0);
        let keys: PublicKeys = read_json(&source.join(PUBLIC_KEYS_PATH)).unwrap();
        let mut entries = BTreeMap::new();
        let mut receipts = Vec::new();
        for sequence in 0..3 {
            let mut entry = template.clone();
            entry.entry["sequence"] = json!(sequence);
            entry.entry["part_number"] = json!(sequence);
            entry.entry_hash = sha256_identifier(&canonical_bytes(&entry.entry).unwrap());
            let mut receipt = receipt_template.receipt.clone();
            receipt["sequence"] = json!(sequence);
            receipt["part_number"] = json!(sequence);
            receipt["entry_hash"] = json!(entry.entry_hash);
            entries.insert(sequence, entry);
            receipts.push(ReceiptRecord {
                receipt,
                receipt_hash: String::new(),
                signature_hex: String::new(),
            });
        }
        fn resign(records: &mut [ReceiptRecord], seed: &[u8; 32]) {
            let mut previous = None;
            for record in records {
                record.receipt["previous_receipt_hash"] = json!(previous);
                record.receipt_hash = sha256_identifier(&canonical_bytes(&record.receipt).unwrap());
                record.signature_hex =
                    hex::encode(sign_canonical(RECEIPT_DOMAIN, &record.receipt, seed).unwrap());
                previous = Some(record.receipt_hash.clone());
            }
        }
        resign(&mut receipts, &seed);
        write_json_lines(&source.join(RECEIPTS_PATH), &receipts);
        assert_eq!(
            verify_receipts(&source, &entries, &keys).unwrap(),
            Some(false)
        );
        for attack in [
            "prefix",
            "suffix",
            "middle",
            "duplicate",
            "reorder",
            "mixed",
            "artifact_id",
            "part_number",
            "part_hash",
        ] {
            let mut altered: Vec<ReceiptRecord> =
                read_json_lines(&source.join(RECEIPTS_PATH)).unwrap();
            match attack {
                "prefix" => {
                    altered.remove(0);
                }
                "suffix" => {
                    altered.pop();
                }
                "middle" => {
                    altered.remove(1);
                }
                "duplicate" => {
                    altered.insert(
                        1,
                        ReceiptRecord {
                            receipt: altered[0].receipt.clone(),
                            receipt_hash: String::new(),
                            signature_hex: String::new(),
                        },
                    );
                }
                "reorder" => altered.swap(0, 1),
                "mixed" => {
                    altered[1].receipt["protocol_version"] = json!("0.2.0");
                    altered[1].receipt["persistence_state"] = json!("hash_registered");
                }
                field => altered[1].receipt[field] = json!("forged"),
            }
            resign(&mut altered, &seed);
            write_json_lines(&source.join(RECEIPTS_PATH), &altered);
            assert!(
                verify_receipts(&source, &entries, &keys).is_err(),
                "accepted {attack}"
            );
            write_json_lines(&source.join(RECEIPTS_PATH), &receipts);
        }
        for record in &mut receipts {
            record.receipt["protocol_version"] = json!("0.2.0");
            record.receipt["persistence_state"] = json!("hash_registered");
        }
        resign(&mut receipts, &seed);
        write_json_lines(&source.join(RECEIPTS_PATH), &receipts);
        assert_eq!(
            verify_receipts(&source, &entries, &keys).unwrap(),
            Some(true)
        );
    }

    fn create_fixture(source: &Path, seed: &[u8; 32], public_key: &[u8; 32]) {
        fs::create_dir_all(source.join("capture")).unwrap();
        fs::create_dir_all(source.join("chain")).unwrap();
        fs::create_dir_all(source.join("signatures")).unwrap();
        fs::write(source.join("capture/recording.webm"), b"original bytes").unwrap();
        fs::write(source.join("capture/screenshot.png"), b"synthetic png").unwrap();

        let artifact_hash = sha256_identifier(b"original bytes");
        let screenshot_hash = sha256_identifier(b"synthetic png");
        let entry = json!({
            "protocol_version": "0.1.0",
            "entry_type": "artifact_part",
            "session_id": "session-test",
            "sequence": 0,
            "artifact_id": "recording",
            "part_number": 0,
            "part_hash": artifact_hash,
            "previous_entry_hash": null,
            "client_clock_id": "clock-test",
            "client_monotonic_time": 1,
            "client_wall_time": "2026-07-30T15:00:00-03:00",
            "server_challenge": "AQID"
        });
        let entry_hash = sha256_identifier(&canonical_bytes(&entry).unwrap());
        let entry_signature = sign_canonical(ENTRY_DOMAIN, &entry, seed).unwrap();
        let chain_record = ChainRecord {
            entry,
            entry_hash: entry_hash.clone(),
            signature_hex: hex::encode(entry_signature),
        };
        fs::write(
            source.join(ENTRIES_PATH),
            format!(
                "{}\n",
                String::from_utf8(canonical_bytes(&chain_record).unwrap()).unwrap()
            ),
        )
        .unwrap();

        let receipt = json!({
            "protocol_version": "0.1.0",
            "session_id": "session-test",
            "sequence": 0,
            "entry_hash": entry_hash,
            "artifact_id": "recording",
            "part_number": 0,
            "part_hash": artifact_hash,
            "previous_receipt_hash": null,
            "server_time": "2026-07-30T18:00:01Z",
            "persistence_state": "durable_staging"
        });
        let receipt_hash = sha256_identifier(&canonical_bytes(&receipt).unwrap());
        let receipt_signature = sign_canonical(RECEIPT_DOMAIN, &receipt, seed).unwrap();
        let receipt_record = ReceiptRecord {
            receipt,
            receipt_hash,
            signature_hex: hex::encode(receipt_signature),
        };
        fs::write(
            source.join(RECEIPTS_PATH),
            format!(
                "{}\n",
                String::from_utf8(canonical_bytes(&receipt_record).unwrap()).unwrap()
            ),
        )
        .unwrap();

        let close = json!({
            "protocol_version": "0.1.0",
            "session_id": "session-test",
            "session_root": entry_hash,
            "last_entry_hash": entry_hash,
            "entry_count": 1,
            "artifacts": [{
                "artifact_id": "recording",
                "path": "capture/recording.webm",
                "size": 14,
                "status": "captured",
                "artifact_hash": artifact_hash
            }, {
                "artifact_id": "screenshot",
                "path": "capture/screenshot.png",
                "size": 13,
                "status": "captured",
                "artifact_hash": screenshot_hash
            }],
            "known_gaps": [],
            "client_key_id": "client-test",
            "client_public_key": chitaozinho_protocol::base64url_encode(public_key)
        });
        fs::write(
            source.join("chain/capture-close.json"),
            canonical_bytes(&close).unwrap(),
        )
        .unwrap();
        let close_signature = sign_canonical(CAPTURE_CLOSE_DOMAIN, &close, seed).unwrap();
        write_hex_file(
            &source.join("signatures/capture-close.client.sig"),
            &close_signature,
        )
        .unwrap();

        let keys = json!({
            "schema_version": "0.1.0",
            "server": {
                "key_id": "server-test",
                "algorithm": "Ed25519",
                "public_key_hex": hex::encode(public_key)
            },
            "client": {
                "key_id": "client-test",
                "algorithm": "Ed25519",
                "public_key_hex": hex::encode(public_key)
            }
        });
        fs::write(
            source.join(PUBLIC_KEYS_PATH),
            canonical_bytes(&keys).unwrap(),
        )
        .unwrap();

        let manifest = json!({
            "schema_version": "0.1.0",
            "session_id": "session-test",
            "status": "complete",
            "capture": {
                "started_at_client": "2026-07-30T15:00:00-03:00",
                "ended_at_client": "2026-07-30T15:01:00-03:00",
                "started_at_server": "2026-07-30T18:00:00Z",
                "ended_at_server": "2026-07-30T18:01:00Z",
                "software": {
                    "name": "Chitãozinho Test",
                    "version": "0.1.0",
                    "commit": "test",
                    "build_hash": sha256_identifier(b"test-build")
                }
            },
            "artifacts": [{
                "artifact_id": "recording",
                "path": "capture/recording.webm",
                "size": 14,
                "media_type": "video/webm",
                "status": "captured",
                "method": "test",
                "provenance": "client_reported",
                "artifact_hash": artifact_hash
            }, {
                "artifact_id": "screenshot",
                "path": "capture/screenshot.png",
                "size": 13,
                "media_type": "image/png",
                "status": "captured",
                "method": "test",
                "provenance": "client_reported",
                "artifact_hash": screenshot_hash
            }],
            "chain": {
                "first_hash": entry_hash,
                "last_hash": entry_hash,
                "entry_count": 1,
                "root_hash": entry_hash
            },
            "capture_close": {
                "path": "chain/capture-close.json",
                "client_signature_path": "signatures/capture-close.client.sig"
            },
            "limitations": [
                "Does not prove authorship.",
                "Does not prove material truth."
            ]
        });
        fs::write(
            source.join(MANIFEST_PATH),
            canonical_bytes(&manifest).unwrap(),
        )
        .unwrap();
    }

    fn create_proof_bundle_fixture(
        source: &Path,
        output: &Path,
        seed: &[u8; 32],
        invalid_root: bool,
    ) {
        let staging = tempfile::tempdir().unwrap();
        let manifest: serde_json::Value = read_json(&source.join(MANIFEST_PATH)).unwrap();
        let manifest_hash = sha256_identifier(&canonical_bytes(&manifest).unwrap());
        let salt = [23_u8; 32];
        let manifest_digest = decode_sha256_identifier(&manifest_hash).unwrap();
        let mut hasher = Sha256::new();
        hasher.update([0_u8]);
        hasher.update(salt);
        hasher.update(manifest_digest);
        let calculated_root: [u8; 32] = hasher.finalize().into();
        let root_hash = if invalid_root {
            format!("sha256:{}", "ff".repeat(32))
        } else {
            format!("sha256:{}", hex::encode(calculated_root))
        };
        let merkle_path = "merkle/session-test.proof.json";
        let proof = json!({
            "schema_version": "0.1.0",
            "algorithm": "sha256-domain-separated-v1",
            "manifest_hash": manifest_hash,
            "salt_hex": hex::encode(salt),
            "root_hash": root_hash,
            "steps": []
        });
        let proof_target = staging.path().join(merkle_path);
        fs::create_dir_all(proof_target.parent().unwrap()).unwrap();
        fs::write(&proof_target, canonical_bytes(&proof).unwrap()).unwrap();

        let document = json!({
            "schema_version": "0.1.0",
            "attestation_id": "session-test-0001",
            "previous_attestation_hash": null,
            "manifest_hash": manifest_hash,
            "created_at": "2026-07-30T18:02:00Z",
            "issuer_key_id": "server-test",
            "timestamp_status": "not_requested",
            "blockchain_status": "not_submitted",
            "blockchain": {
                "merkle_proof_path": merkle_path,
                "checked_at": "2026-07-30T18:02:00Z"
            }
        });
        let record = json!({
            "document_hash": sha256_identifier(&canonical_bytes(&document).unwrap()),
            "signature_hex": hex::encode(
                sign_canonical(ATTESTATION_DOMAIN, &document, seed).unwrap()
            ),
            "document": document
        });
        fs::write(
            staging.path().join(ATTESTATIONS_PATH),
            [canonical_bytes(&record).unwrap(), b"\n".to_vec()].concat(),
        )
        .unwrap();

        let members = [ATTESTATIONS_PATH, merkle_path]
            .into_iter()
            .map(|path| {
                let full_path = staging.path().join(path);
                ProofBundleMember {
                    path: path.to_owned(),
                    size: fs::metadata(&full_path).unwrap().len(),
                    sha256: hash_file(&full_path).unwrap(),
                }
            })
            .collect();
        let index = ProofBundleIndex {
            schema_version: "0.1.0".to_owned(),
            session_id: "session-test".to_owned(),
            manifest_hash,
            created_at: "2026-07-30T18:02:00Z".to_owned(),
            members,
        };
        fs::write(
            staging.path().join(PROOF_BUNDLE_INDEX_PATH),
            canonical_bytes(&index).unwrap(),
        )
        .unwrap();
        write_hex_file(
            &staging.path().join(PROOF_BUNDLE_INDEX_SIGNATURE_PATH),
            &sign_canonical(PROOF_BUNDLE_INDEX_DOMAIN, &index, seed).unwrap(),
        )
        .unwrap();
        create_zip(staging.path(), output).unwrap();
    }

    fn rewrite_zip(source: &Path, target: &Path, altered_path: Option<&str>) {
        let mut input = ZipArchive::new(File::open(source).unwrap()).unwrap();
        let mut writer = ZipWriter::new(File::create(target).unwrap());
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for index in 0..input.len() {
            let mut entry = input.by_index(index).unwrap();
            let name = entry.name().unwrap().into_owned();
            writer.start_file(&name, options).unwrap();
            if altered_path == Some(name.as_str()) {
                writer.write_all(b"Original bytes").unwrap();
            } else {
                io::copy(&mut entry, &mut writer).unwrap();
            }
        }
        writer.finish().unwrap();
    }

    fn rewrite_zip_shape(
        source: &Path,
        target: &Path,
        omitted_path: Option<&str>,
        extra: Option<(&str, &[u8])>,
    ) {
        let mut input = ZipArchive::new(File::open(source).unwrap()).unwrap();
        let mut writer = ZipWriter::new(File::create(target).unwrap());
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for index in 0..input.len() {
            let mut entry = input.by_index(index).unwrap();
            let name = entry.name().unwrap().into_owned();
            if omitted_path == Some(name.as_str()) {
                continue;
            }
            writer.start_file(&name, options).unwrap();
            io::copy(&mut entry, &mut writer).unwrap();
        }
        if let Some((name, bytes)) = extra {
            writer.start_file(name, options).unwrap();
            writer.write_all(bytes).unwrap();
        }
        writer.finish().unwrap();
    }

    fn write_json_lines<T: Serialize>(path: &Path, records: &[T]) {
        let bytes = records
            .iter()
            .flat_map(|record| {
                let mut line = canonical_bytes(record).unwrap();
                line.push(b'\n');
                line
            })
            .collect::<Vec<_>>();
        fs::write(path, bytes).unwrap();
    }
}
