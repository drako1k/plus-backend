use aide::{
	OperationIo,
	axum::{
		ApiRouter,
		routing::{get_with, post_with},
	},
	transform::TransformOperation,
};
use axum::{
	Json,
	extract::State,
	http::StatusCode,
	response::{IntoResponse, Response},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::Utc;
use ed25519_compact::{KeyPair, SecretKey, Seed, Signature};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use super::account::{AuthenticatedPlayer, ClientKind};
use crate::{api::ApiState, commands::Secret};

const CREDENTIAL_PREFIX: &str = "reocred1";
const TICKET_PREFIX: &str = "reotkt1";
const CREDENTIAL_KIND: &str = "reo-join-credential";
const TICKET_KIND: &str = "reo-join-ticket";
const TICKET_AUDIENCE: &str = "reo-server-join";
const CREDENTIAL_TTL_SECONDS: i64 = 24 * 60 * 60;
const TICKET_TTL_SECONDS: i64 = 2 * 60;
const MAX_CLOCK_SKEW_SECONDS: i64 = 60;
const MAX_TOKEN_BYTES: usize = 4096;
const MIN_NONCE_CHARS: usize = 16;
const MAX_NONCE_CHARS: usize = 256;

/// Stateless Ed25519 key used to attest that a launcher was given a join
/// credential. The seed comes from deployment configuration; tickets are then
/// verifiable by servers without calling this backend.
#[derive(Debug, Clone)]
pub(in crate::api) struct JoinAuthKey {
	secret: SecretKey,
	key_id: String,
	public_key: String,
}

impl JoinAuthKey {
	pub(in crate::api) fn new(configured: &Secret) -> Self {
		let secret = if configured.is_empty() {
			tracing::warn!(
				"JOIN_AUTH_SEED is unset; join-auth signatures will change on restart"
			);
			KeyPair::generate().sk
		} else {
			let bytes = base64::engine::general_purpose::STANDARD
				.decode(configured.expose())
				.expect("JOIN_AUTH_SEED must be base64");
			let seed =
				Seed::from_slice(&bytes).expect("JOIN_AUTH_SEED must decode to 32 bytes");
			KeyPair::from_seed(seed).sk
		};
		let public = secret.public_key();
		let fingerprint = URL_SAFE_NO_PAD.encode(Sha256::digest(&public[..]));
		Self {
			secret,
			key_id: format!("reo-{}", &fingerprint[..10]),
			public_key: URL_SAFE_NO_PAD.encode(&public[..]),
		}
	}
}

#[derive(thiserror::Error, Debug, OperationIo)]
pub enum JoinAuthError {
	#[error("Join credentials must be requested by a launcher")]
	LauncherRequired,
	#[error("The join credential is invalid or expired")]
	InvalidCredential,
	#[error("The nonce must be 16-256 base64url characters")]
	InvalidNonce,
	#[error("Unable to encode or sign the join token: {0}")]
	Encoding(#[from] serde_json::Error),
}

impl IntoResponse for JoinAuthError {
	fn into_response(self) -> Response {
		crate::api::error_response(
			match self {
				Self::LauncherRequired => StatusCode::FORBIDDEN,
				Self::InvalidCredential => StatusCode::UNAUTHORIZED,
				Self::InvalidNonce => StatusCode::BAD_REQUEST,
				Self::Encoding(_) => StatusCode::INTERNAL_SERVER_ERROR,
			},
			self,
		)
	}
}

#[derive(Debug, Serialize, Deserialize)]
struct JoinPayload {
	v: u8,
	kind: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	aud: Option<String>,
	sub: Uuid,
	name: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	nonce: Option<String>,
	iat: i64,
	exp: i64,
	jti: String,
	kid: String,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct JoinCredentialResponse {
	/// Opaque launcher join credential to place in `REO_JOIN_CREDENTIAL`.
	credential: String,
	/// Unix time when the credential stops being accepted.
	expires_at: i64,
	/// Key id the server plugin uses to select a verification key.
	key_id: String,
	/// Base64url raw Ed25519 public key for manual server-plugin pinning.
	public_key: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct JoinTicketRequest {
	/// The launcher-scoped credential previously issued to this player.
	credential: String,
	/// Base64url nonce supplied by the protected Minecraft server.
	nonce: String,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct JoinTicketResponse {
	/// Signed nonce-bound proof the client forwards to the Minecraft server.
	ticket: String,
	/// Unix time when the ticket stops being accepted.
	expires_at: i64,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct JoinPublicKey {
	kid: String,
	algorithm: String,
	public_key: String,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct JoinPublicKeysResponse {
	current: String,
	keys: Vec<JoinPublicKey>,
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route(
			"/account/join-credential",
			post_with(self::credential_endpoint, self::credential_doc),
		)
		.api_route(
			"/join-auth/ticket",
			post_with(self::ticket_endpoint, self::ticket_doc),
		)
		.api_route(
			"/join-auth/public-key",
			get_with(self::public_key_endpoint, self::public_key_doc),
		)
}

fn credential_doc(op: TransformOperation) -> TransformOperation {
	op.id("createLauncherJoinCredential")
		.summary("Create a launcher join credential")
		.description(
			"Mints a launcher-scoped join credential for the authenticated player. Tokens minted \
			 by the in-game client are refused; the handoff token a launcher holds is accepted.",
		)
		.tag("account")
}

fn ticket_doc(op: TransformOperation) -> TransformOperation {
	op.id("exchangeLauncherJoinTicket")
		.summary("Exchange a join credential for a server nonce ticket")
		.description(
			"Validates a launcher join credential and signs the protected server's nonce into a \
			 short-lived Ed25519 ticket. Minecraft servers can verify that ticket offline.",
		)
		.tag("launcher")
}

fn public_key_doc(op: TransformOperation) -> TransformOperation {
	op.id("getLauncherJoinPublicKeys")
		.summary("List join-ticket verification keys")
		.tag("launcher")
}

async fn credential_endpoint(
	State(state): State<ApiState>,
	AuthenticatedPlayer(player): AuthenticatedPlayer,
	kind: ClientKind,
) -> Result<Json<JoinCredentialResponse>, JoinAuthError> {
	if kind != ClientKind::Other {
		return Err(JoinAuthError::LauncherRequired);
	}

	let now = Utc::now().timestamp();
	let expires_at = now + CREDENTIAL_TTL_SECONDS;
	let payload = JoinPayload {
		v: 1,
		kind: CREDENTIAL_KIND.to_owned(),
		aud: None,
		sub: player.minecraft_uuid,
		name: player.username.unwrap_or_else(|| "player".to_owned()),
		nonce: None,
		iat: now,
		exp: expires_at,
		jti: Uuid::now_v7().simple().to_string(),
		kid: state.join_auth.key_id.clone(),
	};
	let credential = sign_payload(&state.join_auth, CREDENTIAL_PREFIX, &payload)?;

	Ok(Json(JoinCredentialResponse {
		credential,
		expires_at,
		key_id: state.join_auth.key_id.clone(),
		public_key: state.join_auth.public_key.clone(),
	}))
}

async fn ticket_endpoint(
	State(state): State<ApiState>,
	Json(request): Json<JoinTicketRequest>,
) -> Result<Json<JoinTicketResponse>, JoinAuthError> {
	if !valid_nonce(&request.nonce) {
		return Err(JoinAuthError::InvalidNonce);
	}
	let credential =
		decode_payload(&state.join_auth, CREDENTIAL_PREFIX, &request.credential)?;
	if credential.kind != CREDENTIAL_KIND {
		return Err(JoinAuthError::InvalidCredential);
	}

	let now = Utc::now().timestamp();
	let expires_at = now + TICKET_TTL_SECONDS;
	let payload = JoinPayload {
		v: 1,
		kind: TICKET_KIND.to_owned(),
		aud: Some(TICKET_AUDIENCE.to_owned()),
		sub: credential.sub,
		name: credential.name,
		nonce: Some(request.nonce),
		iat: now,
		exp: expires_at,
		jti: Uuid::now_v7().simple().to_string(),
		kid: state.join_auth.key_id.clone(),
	};
	let ticket = sign_payload(&state.join_auth, TICKET_PREFIX, &payload)?;

	Ok(Json(JoinTicketResponse { ticket, expires_at }))
}

async fn public_key_endpoint(
	State(state): State<ApiState>,
) -> Json<JoinPublicKeysResponse> {
	Json(JoinPublicKeysResponse {
		current: state.join_auth.key_id.clone(),
		keys: vec![JoinPublicKey {
			kid: state.join_auth.key_id.clone(),
			algorithm: "Ed25519".to_owned(),
			public_key: state.join_auth.public_key.clone(),
		}],
	})
}

fn valid_nonce(nonce: &str) -> bool {
	(MIN_NONCE_CHARS..=MAX_NONCE_CHARS).contains(&nonce.len())
		&& nonce
			.bytes()
			.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn sign_payload(
	key: &JoinAuthKey,
	prefix: &str,
	payload: &JoinPayload,
) -> Result<String, JoinAuthError> {
	let bytes = serde_json::to_vec(payload)?;
	let signature = key.secret.sign(&bytes, None);
	Ok(format!(
		"{}.{}.{}",
		prefix,
		URL_SAFE_NO_PAD.encode(&bytes),
		URL_SAFE_NO_PAD.encode(signature.as_ref())
	))
}

fn decode_payload(
	key: &JoinAuthKey,
	prefix: &str,
	token: &str,
) -> Result<JoinPayload, JoinAuthError> {
	if token.len() > MAX_TOKEN_BYTES {
		return Err(JoinAuthError::InvalidCredential);
	}
	let body = token
		.strip_prefix(prefix)
		.and_then(|rest| rest.strip_prefix('.'))
		.ok_or(JoinAuthError::InvalidCredential)?;
	let (payload64, signature64) = body
		.rsplit_once('.')
		.ok_or(JoinAuthError::InvalidCredential)?;
	let payload_bytes = URL_SAFE_NO_PAD
		.decode(payload64)
		.map_err(|_| JoinAuthError::InvalidCredential)?;
	let signature_bytes = URL_SAFE_NO_PAD
		.decode(signature64)
		.map_err(|_| JoinAuthError::InvalidCredential)?;
	let signature = Signature::from_slice(&signature_bytes)
		.map_err(|_| JoinAuthError::InvalidCredential)?;
	key.secret
		.public_key()
		.verify(&payload_bytes, &signature)
		.map_err(|_| JoinAuthError::InvalidCredential)?;

	let payload: JoinPayload = serde_json::from_slice(&payload_bytes)
		.map_err(|_| JoinAuthError::InvalidCredential)?;
	let now = Utc::now().timestamp();
	if payload.v != 1
		|| payload.kid != key.key_id
		|| payload.exp < now
		|| payload.iat > now + MAX_CLOCK_SKEW_SECONDS
		|| payload.jti.len() > 64
		|| payload.name.len() > 64
	{
		return Err(JoinAuthError::InvalidCredential);
	}
	Ok(payload)
}

#[cfg(test)]
mod tests {
	use super::*;

	fn test_key() -> JoinAuthKey {
		JoinAuthKey {
			secret: KeyPair::from_seed(Seed::default()).sk,
			key_id: "test".to_owned(),
			public_key: String::new(),
		}
	}

	fn payload(key: &JoinAuthKey, exp: i64) -> JoinPayload {
		JoinPayload {
			v: 1,
			kind: CREDENTIAL_KIND.to_owned(),
			aud: None,
			sub: Uuid::nil(),
			name: "player".to_owned(),
			nonce: None,
			iat: Utc::now().timestamp(),
			exp,
			jti: "test".to_owned(),
			kid: key.key_id.clone(),
		}
	}

	#[test]
	fn signed_credentials_round_trip() {
		let key = test_key();
		let token = sign_payload(
			&key,
			CREDENTIAL_PREFIX,
			&payload(&key, Utc::now().timestamp() + 60),
		)
		.expect("payload signs");
		let decoded =
			decode_payload(&key, CREDENTIAL_PREFIX, &token).expect("token verifies");
		assert_eq!(decoded.sub, Uuid::nil());
		assert_eq!(decoded.kind, CREDENTIAL_KIND);
	}

	#[test]
	fn wrong_key_or_expiry_is_rejected() {
		let key = test_key();
		let token = sign_payload(
			&key,
			CREDENTIAL_PREFIX,
			&payload(&key, Utc::now().timestamp() + 60),
		)
		.expect("payload signs");
		let other = JoinAuthKey {
			secret: KeyPair::generate().sk,
			key_id: "test".to_owned(),
			public_key: String::new(),
		};
		assert!(decode_payload(&other, CREDENTIAL_PREFIX, &token).is_err());

		let expired = sign_payload(&key, CREDENTIAL_PREFIX, &payload(&key, 1))
			.expect("payload signs");
		assert!(decode_payload(&key, CREDENTIAL_PREFIX, &expired).is_err());
	}
}
