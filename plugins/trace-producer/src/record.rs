//! Building, signing and chaining TRACE records.
//!
//! A record is a JSON object. Its `signature` is Ed25519 over the canonical
//! (RFC 8785) text of the record without the top-level `signature` member. Its
//! digest is `sha256:` plus the lowercase hex SHA-256 of the canonical text of
//! the complete record, and becomes the next record's `prev_record_hash`.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::pkcs8::DecodePrivateKey;
use ed25519_dalek::{Signer as _, SigningKey};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::jcs;

/// `prev_record_hash` of the first record of a chain.
pub const GENESIS: &str = "sha256:0000000000000000000000000000000000000000000000000000000000000000";

fn sha256_tag(bytes: &[u8]) -> String {
	format!("sha256:{}", hex::encode(Sha256::digest(bytes)))
}

/// The producer's Ed25519 key.
pub struct Signer {
	key: SigningKey,
	/// Key selector sent in each record.
	pub kid: String,
}

impl Signer {
	/// Loads a PKCS#8 PEM private key. Without `kid`, the key's RFC 7638
	/// thumbprint (`sha256:<hex>`) is used.
	pub fn from_pkcs8_pem(pem: &str, kid: Option<String>) -> Result<Self, String> {
		let key = SigningKey::from_pkcs8_pem(pem.trim())
			.map_err(|e| format!("signing key is not an Ed25519 PKCS#8 PEM key: {e}"))?;
		let mut signer = Self {
			key,
			kid: String::new(),
		};
		signer.kid = match kid {
			Some(kid) if !kid.is_empty() => kid,
			_ => signer.thumbprint(),
		};
		Ok(signer)
	}

	/// The public key as a JWK, as a collector's key registration expects it.
	pub fn public_jwk(&self) -> Value {
		json!({
			"kty": "OKP",
			"crv": "Ed25519",
			"x": URL_SAFE_NO_PAD.encode(self.key.verifying_key().as_bytes()),
		})
	}

	/// RFC 7638 thumbprint of the public key, as `sha256:<hex>`.
	pub fn thumbprint(&self) -> String {
		let x = URL_SAFE_NO_PAD.encode(self.key.verifying_key().as_bytes());
		sha256_tag(format!(r#"{{"crv":"Ed25519","kty":"OKP","x":"{x}"}}"#).as_bytes())
	}

	fn sign(&self, bytes: &[u8]) -> String {
		URL_SAFE_NO_PAD.encode(self.key.sign(bytes).to_bytes())
	}

	#[cfg(test)]
	pub fn from_seed(seed: [u8; 32], kid: &str) -> Self {
		Self {
			key: SigningKey::from_bytes(&seed),
			kid: kid.to_string(),
		}
	}

	#[cfg(test)]
	pub fn verifying_key(&self) -> ed25519_dalek::VerifyingKey {
		self.key.verifying_key()
	}
}

/// A reference to the token the call was made with. Never the token itself.
#[derive(Debug, Clone, PartialEq)]
pub struct TokenRef {
	pub issuer: String,
	pub token_type: String,
	pub jti: String,
}

/// The record that authorized this invocation, when the gateway knows it.
#[derive(Debug, Clone, PartialEq)]
pub struct Parent {
	pub producer_id: String,
	pub record_id: String,
	pub relationship_type: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
	Success,
	Failure,
}

impl Outcome {
	fn as_str(self) -> &'static str {
		match self {
			Outcome::Success => "SUCCESS",
			Outcome::Failure => "FAILURE",
		}
	}
}

/// One mediated tool call, as observed by the gateway.
#[derive(Debug, Clone, PartialEq)]
pub struct Invocation {
	pub record_id: String,
	pub signed_at: u64,
	pub trace_execution_id: String,
	pub execution_authority: String,
	pub workload_id: String,
	pub action: String,
	pub resource_type: String,
	pub outcome: Outcome,
	pub token: Option<TokenRef>,
	/// MCP target and tool name, carried as `trace.event.mcp`.
	pub mcp: Option<(String, String)>,
	pub parent: Option<Parent>,
}

/// What every record of this producer carries.
pub struct Identity {
	pub producer_id: String,
	pub producer_version: Option<String>,
	pub enforcement_point_id: String,
	pub profile: String,
}

/// A signed record, ready to submit.
#[derive(Debug, Clone)]
pub struct Signed {
	/// Canonical text of the complete record. These exact bytes are submitted,
	/// and resubmitted on a retry.
	pub text: String,
	pub record_id: String,
	pub digest: String,
	pub sequence_number: u64,
}

/// A strictly linear sequence of records from one producer instance.
pub struct Chain {
	pub producer_instance_id: String,
	pub producer_chain_id: String,
	next_sequence: u64,
	prev_hash: String,
}

impl Chain {
	pub fn new(producer_instance_id: String) -> Self {
		Self {
			producer_instance_id,
			producer_chain_id: uuid::Uuid::now_v7().to_string(),
			next_sequence: 1,
			prev_hash: GENESIS.to_string(),
		}
	}

	/// Signs `invocation` at the chain's current position. The position is not
	/// taken until [`Chain::advance`], so a record the collector never stored
	/// leaves no hole in the chain.
	pub fn sign(
		&self,
		signer: &Signer,
		identity: &Identity,
		invocation: &Invocation,
	) -> Result<Signed, String> {
		let mut event = Map::new();
		event.insert(
			"invocation".into(),
			json!({
				"action": invocation.action,
				"resource_type": invocation.resource_type,
				"outcome": invocation.outcome.as_str(),
			}),
		);
		event.insert(
			"enforcement_point_id".into(),
			json!(identity.enforcement_point_id),
		);
		if let Some(token) = &invocation.token {
			event.insert(
				"tokens".into(),
				json!([{ "issuer": token.issuer, "token_type": token.token_type, "jti": token.jti }]),
			);
		}
		if let Some((target, tool)) = &invocation.mcp {
			event.insert(
				"mcp".into(),
				json!({ "method": "tools/call", "target": target, "tool": tool }),
			);
		}

		let mut record = Map::new();
		record.insert("producer".into(), json!(identity.producer_id));
		if let Some(version) = &identity.producer_version {
			record.insert("producer_version".into(), json!(version));
		}
		record.insert("kid".into(), json!(signer.kid));
		record.insert("record_id".into(), json!(invocation.record_id));
		record.insert(
			"trace".into(),
			json!({
				"eat_profile": identity.profile,
				"event_kind": "CAPABILITY_INVOKED",
				"signed_at": invocation.signed_at,
				"trace_execution_id": invocation.trace_execution_id,
				"execution_authority": invocation.execution_authority,
				"subject": { "workload_id": invocation.workload_id },
				"event": Value::Object(event),
			}),
		);
		record.insert(
			"producer_chain".into(),
			json!({
				"producer_id": identity.producer_id,
				"producer_instance_id": self.producer_instance_id,
				"producer_chain_id": self.producer_chain_id,
				"sequence_number": self.next_sequence,
				"prev_record_hash": self.prev_hash,
			}),
		);
		if let Some(parent) = &invocation.parent {
			record.insert(
				"parent_record_ids".into(),
				json!([{
					"producer_id": parent.producer_id,
					"record_id": parent.record_id,
					"relationship_type": parent.relationship_type,
				}]),
			);
		}

		let mut record = Value::Object(record);
		let signature = signer.sign(jcs::canonicalize(&record)?.as_bytes());
		record["signature"] = json!(signature);
		let text = jcs::canonicalize(&record)?;
		let digest = sha256_tag(text.as_bytes());
		Ok(Signed {
			text,
			record_id: invocation.record_id.clone(),
			digest,
			sequence_number: self.next_sequence,
		})
	}

	/// Takes the position `signed` was signed at.
	pub fn advance(&mut self, signed: &Signed) {
		self.next_sequence = signed.sequence_number + 1;
		self.prev_hash = signed.digest.clone();
	}
}

/// Signs an arbitrary record object and returns its signature and digest.
/// Used to check this implementation against published vectors.
#[cfg(test)]
pub fn sign_value(signer: &Signer, record: &Value) -> (String, String) {
	let mut record = record.clone();
	record.as_object_mut().unwrap().remove("signature");
	let signature = signer.sign(jcs::canonicalize(&record).unwrap().as_bytes());
	record["signature"] = json!(signature);
	let digest = sha256_tag(jcs::canonicalize(&record).unwrap().as_bytes());
	(signature, digest)
}
