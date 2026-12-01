//! Deciding a tool call's outcome from the response the gateway returned.
//!
//! The response to a `tools/call` request is a JSON-RPC response, either as a
//! JSON body or as the last response message of an event stream. The body is
//! observed as it passes through; it is never changed.

use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::Bytes;
use http_body::{Body, Frame, SizeHint};
use serde_json::Value;

use crate::record::Outcome;

/// Bytes of a response kept to decide its outcome.
const OBSERVED_LIMIT: usize = 4 * 1024 * 1024;

/// Decides the outcome from the status and the observed body. A call succeeded
/// when the gateway returned a tool result that is not an error. Anything else,
/// including a response that ended early or could not be read, is a failure.
pub fn classify(status: Option<u16>, body: &[u8], complete: bool) -> Outcome {
	if !complete || !status.is_some_and(|s| (200..300).contains(&s)) {
		return Outcome::Failure;
	}
	let Ok(text) = std::str::from_utf8(body) else {
		return Outcome::Failure;
	};
	let terminal = match serde_json::from_str::<Value>(text.trim()) {
		Ok(message) => jsonrpc_response(message),
		// An event stream: the last JSON-RPC response in a `data:` line.
		Err(_) => text
			.lines()
			.filter_map(|line| line.strip_prefix("data:"))
			.filter_map(|data| serde_json::from_str::<Value>(data.trim()).ok())
			.filter_map(jsonrpc_response)
			.next_back(),
	};
	match terminal {
		Some(message) => {
			let is_error = message.get("error").is_some()
				|| message
					.pointer("/result/isError")
					.and_then(Value::as_bool)
					.unwrap_or(false);
			if is_error {
				Outcome::Failure
			} else {
				Outcome::Success
			}
		},
		None => Outcome::Failure,
	}
}

/// A JSON-RPC response has a result or an error and no method. Requests and
/// notifications the server sends on the same stream have a method.
fn jsonrpc_response(message: Value) -> Option<Value> {
	let is_response = message.get("method").is_none()
		&& (message.get("result").is_some() || message.get("error").is_some());
	is_response.then_some(message)
}

/// A response body that reports what passed through it once it ends.
pub struct Observed<B, F: FnOnce(&[u8], bool)> {
	inner: B,
	seen: Vec<u8>,
	truncated: bool,
	/// The inner body said it has no more frames, even if it was not polled again.
	ended: bool,
	done: Option<F>,
}

impl<B, F: FnOnce(&[u8], bool)> Observed<B, F> {
	/// `done` is called once with the observed bytes and whether the body was
	/// seen to its end within the limit.
	pub fn new(inner: B, done: F) -> Self {
		Self {
			inner,
			seen: Vec::new(),
			truncated: false,
			ended: false,
			done: Some(done),
		}
	}

	fn finish(&mut self, ended: bool) {
		if let Some(done) = self.done.take() {
			done(&self.seen, ended && !self.truncated);
		}
	}
}

impl<B, F> Body for Observed<B, F>
where
	B: Body<Data = Bytes> + Unpin,
	F: FnOnce(&[u8], bool) + Unpin,
{
	type Data = Bytes;
	type Error = B::Error;

	fn poll_frame(
		mut self: Pin<&mut Self>,
		cx: &mut Context<'_>,
	) -> Poll<Option<Result<Frame<Bytes>, B::Error>>> {
		let this = &mut *self;
		let polled = Pin::new(&mut this.inner).poll_frame(cx);
		match &polled {
			Poll::Ready(Some(Ok(frame))) => {
				if let Some(data) = frame.data_ref() {
					if this.seen.len() + data.len() <= OBSERVED_LIMIT {
						this.seen.extend_from_slice(data);
					} else {
						this.truncated = true;
					}
				}
			},
			Poll::Ready(Some(Err(_))) => this.finish(false),
			Poll::Ready(None) => this.finish(true),
			Poll::Pending => {},
		}
		if this.inner.is_end_stream() {
			this.ended = true;
		}
		polled
	}

	fn is_end_stream(&self) -> bool {
		self.inner.is_end_stream()
	}

	fn size_hint(&self) -> SizeHint {
		self.inner.size_hint()
	}
}

impl<B, F: FnOnce(&[u8], bool)> Drop for Observed<B, F> {
	/// A body dropped before its end (the client went away, say) still reports.
	fn drop(&mut self) {
		let ended = self.ended;
		self.finish(ended);
	}
}
