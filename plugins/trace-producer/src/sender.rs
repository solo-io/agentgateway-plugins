//! Submitting records to the collector, in chain order, off the request path.
//!
//! One worker owns the chain. It signs a record, submits it, and only then
//! moves on, so records reach the collector in sequence and a chain's first
//! record is accepted before the rest. A record is signed once; every retry
//! sends the same bytes.

use std::future::Future;
use std::pin::Pin;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::Value;

use crate::record::{Chain, Identity, Invocation, Signed, Signer};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A collector's or token endpoint's answer.
#[derive(Debug, Clone, Default)]
pub struct Reply {
	pub status: u16,
	pub retry_after: Option<Duration>,
	pub body: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
	Info,
	Warn,
	Error,
}

/// What the worker needs from its surroundings. The gateway provides it in
/// production; tests provide their own.
pub trait Host: Send + 'static {
	/// POSTs `body` to `url`. `Err` is a failure to get any answer.
	fn post(
		&self,
		url: &str,
		headers: Vec<(&'static str, String)>,
		body: Vec<u8>,
	) -> BoxFuture<'_, Result<Reply, String>>;
	fn sleep(&self, duration: Duration) -> BoxFuture<'_, ()>;
	fn log(&self, level: Level, message: String);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientAuth {
	Basic,
	Post,
}

/// Where records go and how the producer authenticates there.
pub struct Collector {
	pub url: String,
	pub token_url: String,
	pub client_id: String,
	pub client_secret: String,
	pub client_auth: ClientAuth,
	pub scope: String,
	pub max_attempts: u32,
}

const FIRST_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(300);
/// A token is replaced this long before it expires.
const TOKEN_MARGIN: Duration = Duration::from_secs(30);

/// How one submission ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Delivery {
	/// The collector stored the record (or already had it).
	Accepted,
	/// The collector refused the record; sending it again cannot succeed.
	Refused(String),
	/// No answer that settles it after every attempt.
	GaveUp(String),
}

pub struct Worker<H: Host> {
	host: H,
	signer: Signer,
	identity: Identity,
	collector: Collector,
	chain: Chain,
	token: Option<(String, Instant)>,
}

impl<H: Host> Worker<H> {
	pub fn new(
		host: H,
		signer: Signer,
		identity: Identity,
		collector: Collector,
		chain: Chain,
	) -> Self {
		Self {
			host,
			signer,
			identity,
			collector,
			chain,
			token: None,
		}
	}

	/// Signs `invocation` at the chain's position and submits it. The chain
	/// moves on only when the collector has the record.
	pub async fn handle(&mut self, invocation: Invocation) -> Delivery {
		let signed = match self.chain.sign(&self.signer, &self.identity, &invocation) {
			Ok(signed) => signed,
			Err(error) => {
				self.host.log(
					Level::Error,
					format!("record {} not signed: {error}", invocation.record_id),
				);
				return Delivery::Refused(error);
			},
		};
		let delivery = self.submit(&signed).await;
		match &delivery {
			Delivery::Accepted => self.chain.advance(&signed),
			Delivery::Refused(why) => self.host.log(
				Level::Error,
				format!(
					"collector refused record {} (chain {} sequence {}): {why}",
					signed.record_id, self.chain.producer_chain_id, signed.sequence_number
				),
			),
			Delivery::GaveUp(why) => self.host.log(
				Level::Error,
				format!(
					"record {} (chain {} sequence {}) not delivered after {} attempts: {why}",
					signed.record_id,
					self.chain.producer_chain_id,
					signed.sequence_number,
					self.collector.max_attempts
				),
			),
		}
		delivery
	}

	async fn submit(&mut self, signed: &Signed) -> Delivery {
		let mut backoff = FIRST_BACKOFF;
		let mut last = String::new();
		let mut fresh_token_tried = false;
		for attempt in 1..=self.collector.max_attempts {
			let wait = match self.attempt(signed, &mut fresh_token_tried).await {
				Ok(delivery) => return delivery,
				Err((why, retry_after)) => {
					last = why;
					retry_after.unwrap_or(backoff).min(MAX_BACKOFF)
				},
			};
			if attempt < self.collector.max_attempts {
				self.host.log(
					Level::Warn,
					format!(
						"record {} attempt {attempt} failed, retrying in {}s: {last}",
						signed.record_id,
						wait.as_secs()
					),
				);
				self.host.sleep(wait).await;
				backoff = (backoff * 2).min(MAX_BACKOFF);
			}
		}
		Delivery::GaveUp(last)
	}

	/// One submission. `Ok` settles the record; `Err` is worth another attempt.
	async fn attempt(
		&mut self,
		signed: &Signed,
		fresh_token_tried: &mut bool,
	) -> Result<Delivery, (String, Option<Duration>)> {
		let token = self.access_token().await.map_err(|e| (e, None))?;
		let reply = self
			.host
			.post(
				&self.collector.url,
				vec![
					("content-type", "application/json".to_string()),
					("authorization", format!("Bearer {token}")),
				],
				signed.text.clone().into_bytes(),
			)
			.await
			.map_err(|e| (format!("no answer from the collector: {e}"), None))?;
		let detail = describe(&reply);
		match reply.status {
			200..=299 => {
				self.host.log(
					Level::Info,
					format!(
						"record {} accepted (chain {} sequence {}, digest {}): {detail}",
						signed.record_id, self.chain.producer_chain_id, signed.sequence_number, signed.digest
					),
				);
				Ok(Delivery::Accepted)
			},
			// The token may have expired or been revoked: get a new one, once.
			401 if !*fresh_token_tried => {
				*fresh_token_tried = true;
				self.token = None;
				Err((detail, Some(Duration::ZERO)))
			},
			408 | 429 | 500..=599 => Err((detail, reply.retry_after)),
			_ => Ok(Delivery::Refused(detail)),
		}
	}

	async fn access_token(&mut self) -> Result<String, String> {
		if let Some((token, expires)) = &self.token
			&& Instant::now() + TOKEN_MARGIN < *expires
		{
			return Ok(token.clone());
		}
		let mut form = vec![
			("grant_type", "client_credentials".to_string()),
			("scope", self.collector.scope.clone()),
		];
		let mut headers = vec![
			(
				"content-type",
				"application/x-www-form-urlencoded".to_string(),
			),
			("accept", "application/json".to_string()),
		];
		match self.collector.client_auth {
			ClientAuth::Basic => {
				let pair = format!(
					"{}:{}",
					form_encode(&self.collector.client_id),
					form_encode(&self.collector.client_secret)
				);
				headers.push(("authorization", format!("Basic {}", STANDARD.encode(pair))));
			},
			ClientAuth::Post => {
				form.push(("client_id", self.collector.client_id.clone()));
				form.push(("client_secret", self.collector.client_secret.clone()));
			},
		}
		let body = form
			.iter()
			.map(|(k, v)| format!("{k}={}", form_encode(v)))
			.collect::<Vec<_>>()
			.join("&");
		let reply = self
			.host
			.post(&self.collector.token_url, headers, body.into_bytes())
			.await
			.map_err(|e| format!("no answer from the token endpoint: {e}"))?;
		if !(200..300).contains(&reply.status) {
			return Err(format!("token endpoint: {}", describe(&reply)));
		}
		let answer: Value = serde_json::from_slice(&reply.body)
			.map_err(|e| format!("token endpoint answer is not JSON: {e}"))?;
		let token = answer
			.get("access_token")
			.and_then(Value::as_str)
			.ok_or("token endpoint answer has no access_token")?
			.to_string();
		let lifetime = answer
			.get("expires_in")
			.and_then(Value::as_u64)
			.unwrap_or(60);
		self.token = Some((
			token.clone(),
			Instant::now() + Duration::from_secs(lifetime),
		));
		Ok(token)
	}
}

/// The status and the start of the answer, for a log line. A collector's
/// answers hold no secrets; a token endpoint's error answers do not either.
fn describe(reply: &Reply) -> String {
	let body = String::from_utf8_lossy(&reply.body);
	let body: String = body.chars().take(600).collect();
	format!("HTTP {} {}", reply.status, body.trim())
}

/// `application/x-www-form-urlencoded` encoding of one value.
fn form_encode(value: &str) -> String {
	let mut out = String::new();
	for byte in value.bytes() {
		match byte {
			b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'*' => out.push(byte as char),
			b' ' => out.push('+'),
			other => out.push_str(&format!("%{other:02X}")),
		}
	}
	out
}

/// The request path's handle on the worker.
pub struct Queue {
	tx: SyncSender<Invocation>,
}

impl Queue {
	/// Hands a record to the worker without waiting. Returns false when the
	/// worker is this far behind: evidence must not hold up traffic.
	pub fn offer(&self, invocation: Invocation) -> bool {
		self.tx.try_send(invocation).is_ok()
	}
}

/// Starts the worker on its own thread. It ends when the queue is dropped and
/// the records already queued have been handled.
pub fn start<H: Host>(worker: Worker<H>, capacity: usize) -> Queue {
	let (tx, rx) = sync_channel(capacity);
	std::thread::Builder::new()
		.name("trace-producer".into())
		.spawn(move || run(worker, rx))
		.expect("start the trace-producer thread");
	Queue { tx }
}

fn run<H: Host>(mut worker: Worker<H>, rx: Receiver<Invocation>) {
	while let Ok(invocation) = rx.recv() {
		futures_executor::block_on(worker.handle(invocation));
	}
}
