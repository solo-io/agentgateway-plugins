use std::collections::VecDeque;
use std::sync::Mutex;

use agentgateway_sdk::testing::{TestEnvironment, TestRequest, TestResponse};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::Verifier;
use futures_executor::block_on;
use http::StatusCode;
use serde_json::{Value, json};

use super::*;
use crate::record::{GENESIS, sign_value};
use crate::sender::Delivery;

// --- canonical form -------------------------------------------------------

#[test]
fn canonical_form_sorts_members_and_escapes_like_json_stringify() {
	let value = json!({ "b": [1, "x", null, true], "a": { "z": "q\"\\\n\u{1}é", "y": -3 } });
	assert_eq!(
		jcs::canonicalize(&value).unwrap(),
		r#"{"a":{"y":-3,"z":"q\"\\\n\u0001é"},"b":[1,"x",null,true]}"#
	);
}

#[test]
fn canonical_form_orders_names_by_utf16_code_unit() {
	// U+10000 is the surrogate pair D800 DC00 in UTF-16, which sorts before U+E000.
	let value = json!({ "\u{e000}": 1, "\u{10000}": 2 });
	assert_eq!(
		jcs::canonicalize(&value).unwrap(),
		"{\"\u{10000}\":2,\"\u{e000}\":1}"
	);
}

#[test]
fn canonical_form_refuses_numbers_it_cannot_format_exactly() {
	assert!(jcs::canonicalize(&json!({ "n": 1.5 })).is_err());
	assert!(jcs::canonicalize(&json!({ "n": 9007199254740992u64 })).is_err());
	assert!(jcs::canonicalize(&json!({ "n": 9007199254740991u64 })).is_ok());
}

// --- signing, against a known answer ----------------------------------------

/// A record signed outside this crate, with OpenSSL: the key is TEST 1 of
/// RFC 8032 section 7.1, the signed bytes the record as compact JSON with
/// sorted member names, the digest the SHA-256 of the same with the signature.
#[test]
fn signature_and_digest_match_a_record_signed_with_openssl() {
	let seed: [u8; 32] =
		hex::decode("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60")
			.unwrap()
			.try_into()
			.unwrap();
	let record = json!({
		"producer": "example-gateway",
		"kid": "rfc8032-test-1",
		"record_id": "0191f3a0-7b20-7e4c-9f63-5c4b9d2e1f63",
		"trace": {
			"eat_profile": "tag:jans.io,2026:trace-v1",
			"event_kind": "CAPABILITY_INVOKED",
			"signed_at": 1_795_629_258,
			"trace_execution_id": "0191f3a0-7b1f-7000-8000-000000000001",
			"execution_authority": "example/gateway",
			"subject": { "workload_id": "research-agent" },
			"event": {
				"invocation": { "action": "tools/call", "resource_type": "mcp.tool", "outcome": "SUCCESS" },
				"enforcement_point_id": "example/gateway",
				"tokens": [{ "issuer": "https://as.example", "token_type": "access_token", "jti": "abc" }],
				"mcp": { "method": "tools/call", "target": "research", "tool": "account_info" }
			}
		},
		"producer_chain": {
			"producer_id": "example-gateway",
			"producer_instance_id": "gateway-1",
			"producer_chain_id": "0191f3a0-7b00-7000-8000-000000000000",
			"sequence_number": 1,
			"prev_record_hash": GENESIS
		}
	});
	let signer = Signer::from_seed(seed, "rfc8032-test-1");
	assert_eq!(
		hex::encode(signer.verifying_key().as_bytes()),
		"d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"
	);
	let (signature, digest) = sign_value(&signer, &record);
	assert_eq!(
		signature,
		"MI6ULvif2lwsIL7lmTsCDATRd_l5VBMJK2DZVA9pFMgPSDENTeUsrKva1y10cOv0KoDJ74yIiNMYAAGXuIqcBA"
	);
	assert_eq!(
		digest,
		"sha256:991248664cf159e2cab5b9cc52bbf3add0568c99f24e1880f733792b28553c1f"
	);
}

// --- records and the chain -------------------------------------------------

fn signer() -> Signer {
	Signer::from_seed([7; 32], "test-key")
}

fn identity() -> Identity {
	Identity {
		producer_id: "example-gateway".into(),
		producer_version: None,
		enforcement_point_id: "example/gateway".into(),
		profile: DEFAULT_PROFILE.into(),
	}
}

fn invocation(record_id: &str) -> Invocation {
	Invocation {
		record_id: record_id.into(),
		signed_at: 1_795_629_258,
		trace_execution_id: "e90734e0a6aac930487159f29ab39dc7".into(),
		execution_authority: "https://as.example".into(),
		workload_id: "research-agent".into(),
		action: "tools/call".into(),
		resource_type: "mcp.tool".into(),
		outcome: Outcome::Success,
		token: Some(TokenRef {
			issuer: "https://as.example".into(),
			token_type: "access_token".into(),
			jti: "abc".into(),
		}),
		mcp: Some(("research".into(), "account_info".into())),
		parent: None,
	}
}

fn verify(signer: &Signer, text: &str) -> Value {
	let mut record: Value = serde_json::from_str(text).unwrap();
	let signature = record.as_object_mut().unwrap().remove("signature").unwrap();
	let signature: [u8; 64] = URL_SAFE_NO_PAD
		.decode(signature.as_str().unwrap())
		.unwrap()
		.try_into()
		.unwrap();
	signer
		.verifying_key()
		.verify(
			jcs::canonicalize(&record).unwrap().as_bytes(),
			&ed25519_dalek::Signature::from_bytes(&signature),
		)
		.expect("the signature covers the record without its signature member");
	record
}

#[test]
fn a_record_has_the_capability_invoked_shape() {
	let (signer, chain) = (signer(), Chain::new("pod-1".into()));
	let signed = chain
		.sign(
			&signer,
			&identity(),
			&invocation("0191f3a0-7b20-7e4c-9f63-5c4b9d2e1f63"),
		)
		.unwrap();
	// The submitted text is already canonical.
	let parsed: Value = serde_json::from_str(&signed.text).unwrap();
	assert_eq!(jcs::canonicalize(&parsed).unwrap(), signed.text);
	assert_eq!(parsed["signature"].as_str().unwrap().len(), 86);

	let record = verify(&signer, &signed.text);
	assert_eq!(record["producer"], "example-gateway");
	assert_eq!(record["producer"], record["producer_chain"]["producer_id"]);
	assert_eq!(record["kid"], "test-key");
	assert_eq!(record["trace"]["eat_profile"], DEFAULT_PROFILE);
	assert_eq!(record["trace"]["event_kind"], "CAPABILITY_INVOKED");
	assert_eq!(
		record["trace"]["subject"],
		json!({ "workload_id": "research-agent" })
	);
	let event = &record["trace"]["event"];
	assert_eq!(
		event["invocation"],
		json!({ "action": "tools/call", "resource_type": "mcp.tool", "outcome": "SUCCESS" })
	);
	assert_eq!(event["enforcement_point_id"], "example/gateway");
	assert_eq!(
		event["tokens"],
		json!([{ "issuer": "https://as.example", "token_type": "access_token", "jti": "abc" }])
	);
	// Members a collector derives or forbids are never signed.
	for forbidden in ["capability_id", "outcome"] {
		assert!(event.get(forbidden).is_none());
	}
	assert!(event["invocation"].get("resource_id").is_none());
	assert!(record.get("parent_record_ids").is_none());
}

#[test]
fn a_chain_starts_at_the_genesis_hash_and_links_each_record_to_the_last() {
	let (signer, mut chain) = (signer(), Chain::new("pod-1".into()));
	let first = chain.sign(&signer, &identity(), &invocation("a")).unwrap();
	let record: Value = serde_json::from_str(&first.text).unwrap();
	assert_eq!(record["producer_chain"]["sequence_number"], 1);
	assert_eq!(record["producer_chain"]["prev_record_hash"], GENESIS);

	// Until the position is taken, the next record is signed at the same one.
	let again = chain.sign(&signer, &identity(), &invocation("b")).unwrap();
	assert_eq!(again.sequence_number, 1);

	chain.advance(&first);
	let second = chain.sign(&signer, &identity(), &invocation("b")).unwrap();
	let record: Value = serde_json::from_str(&second.text).unwrap();
	assert_eq!(record["producer_chain"]["sequence_number"], 2);
	assert_eq!(
		record["producer_chain"]["prev_record_hash"],
		first.digest.as_str()
	);
}

// --- outcome ----------------------------------------------------------------

#[test]
fn outcome_is_success_only_for_a_tool_result_that_is_not_an_error() {
	let ok = br#"{"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"text","text":"x"}],"isError":false}}"#;
	let tool_error = br#"{"jsonrpc":"2.0","id":1,"result":{"content":[],"isError":true}}"#;
	let rpc_error = br#"{"jsonrpc":"2.0","id":1,"error":{"code":-32603,"message":"x"}}"#;
	let stream = b"event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{}}\n\n\
event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"content\":[]}}\n\n";
	assert_eq!(classify(Some(200), ok, true), Outcome::Success);
	assert_eq!(classify(Some(200), stream, true), Outcome::Success);
	assert_eq!(classify(Some(200), tool_error, true), Outcome::Failure);
	assert_eq!(classify(Some(200), rpc_error, true), Outcome::Failure);
	// A response that did not end, a refusal status, and a body with no answer.
	assert_eq!(classify(Some(200), ok, false), Outcome::Failure);
	assert_eq!(classify(Some(403), ok, true), Outcome::Failure);
	assert_eq!(classify(Some(202), b"", true), Outcome::Failure);
}

// --- delivery ---------------------------------------------------------------

/// One POST the worker made: URL, headers, body.
type Post = (String, Vec<(&'static str, String)>, Vec<u8>);

#[derive(Default)]
struct FakeState {
	replies: VecDeque<Reply>,
	posts: Vec<Post>,
	token_requests: usize,
}

#[derive(Clone, Default)]
struct FakeHost(std::sync::Arc<Mutex<FakeState>>);

impl FakeHost {
	fn with(replies: impl IntoIterator<Item = u16>) -> Self {
		let host = Self::default();
		host.0.lock().unwrap().replies = replies
			.into_iter()
			.map(|status| Reply {
				status,
				retry_after: None,
				body: br#"{"accepted":true}"#.to_vec(),
			})
			.collect();
		host
	}
	fn record_posts(&self) -> Vec<Vec<u8>> {
		let state = self.0.lock().unwrap();
		state
			.posts
			.iter()
			.filter(|(url, ..)| url == "https://lock.example/trace")
			.map(|(_, _, body)| body.clone())
			.collect()
	}
}

impl Host for FakeHost {
	fn post(
		&self,
		url: &str,
		headers: Vec<(&'static str, String)>,
		body: Vec<u8>,
	) -> BoxFuture<'_, std::result::Result<Reply, String>> {
		let mut state = self.0.lock().unwrap();
		state.posts.push((url.to_string(), headers, body));
		let reply = if url == "https://as.example/token" {
			state.token_requests += 1;
			Reply {
				status: 200,
				retry_after: None,
				body: format!(
					r#"{{"access_token":"token-{}","expires_in":300}}"#,
					state.token_requests
				)
				.into_bytes(),
			}
		} else {
			state
				.replies
				.pop_front()
				.expect("an answer for each submission")
		};
		Box::pin(async move { Ok(reply) })
	}
	fn sleep(&self, _: Duration) -> BoxFuture<'_, ()> {
		Box::pin(async {})
	}
	fn log(&self, _: Level, _: String) {}
}

fn worker(host: FakeHost) -> Worker<FakeHost> {
	Worker::new(
		host,
		signer(),
		identity(),
		Collector {
			url: "https://lock.example/trace".into(),
			token_url: "https://as.example/token".into(),
			client_id: "gateway".into(),
			client_secret: "s3cret/+".into(),
			client_auth: ClientAuth::Basic,
			scope: DEFAULT_SCOPE.into(),
			max_attempts: 3,
		},
		Chain::new("pod-1".into()),
	)
}

fn sequence(body: &[u8]) -> u64 {
	let record: Value = serde_json::from_slice(body).unwrap();
	record["producer_chain"]["sequence_number"]
		.as_u64()
		.unwrap()
}

#[test]
fn records_are_submitted_in_order_with_one_token() {
	let host = FakeHost::with([202, 202]);
	let mut worker = worker(host.clone());
	assert_eq!(block_on(worker.handle(invocation("a"))), Delivery::Accepted);
	assert_eq!(block_on(worker.handle(invocation("b"))), Delivery::Accepted);
	let posts = host.record_posts();
	assert_eq!(
		posts.iter().map(|b| sequence(b)).collect::<Vec<_>>(),
		[1, 2]
	);

	let state = host.0.lock().unwrap();
	assert_eq!(state.token_requests, 1);
	let (_, headers, body) = &state.posts[0];
	assert_eq!(
		String::from_utf8_lossy(body),
		"grant_type=client_credentials&scope=https%3A%2F%2Fjans.io%2Foauth%2Flock%2Ftrace.write"
	);
	// client_secret_basic: the form-encoded id and secret, then base64.
	let basic = headers.iter().find(|(n, _)| *n == "authorization").unwrap();
	assert_eq!(basic.1, "Basic Z2F0ZXdheTpzM2NyZXQlMkYlMkI=");
	let (_, headers, _) = &state.posts[1];
	assert!(headers.contains(&("authorization", "Bearer token-1".to_string())));
	assert!(headers.contains(&("content-type", "application/json".to_string())));
}

#[test]
fn a_retry_sends_the_same_bytes() {
	let host = FakeHost::with([503, 202]);
	let mut worker = worker(host.clone());
	assert_eq!(block_on(worker.handle(invocation("a"))), Delivery::Accepted);
	let posts = host.record_posts();
	assert_eq!(posts.len(), 2);
	assert_eq!(posts[0], posts[1]);
}

#[test]
fn a_refused_record_leaves_no_hole_in_the_chain() {
	let host = FakeHost::with([400, 202]);
	let mut worker = worker(host.clone());
	assert!(matches!(
		block_on(worker.handle(invocation("a"))),
		Delivery::Refused(_)
	));
	assert_eq!(block_on(worker.handle(invocation("b"))), Delivery::Accepted);
	let posts = host.record_posts();
	// The record after a refused one takes the refused one's position.
	assert_eq!(
		posts.iter().map(|b| sequence(b)).collect::<Vec<_>>(),
		[1, 1]
	);
	let record: Value = serde_json::from_slice(&posts[1]).unwrap();
	assert_eq!(record["record_id"], "b");
	assert_eq!(record["producer_chain"]["prev_record_hash"], GENESIS);
}

#[test]
fn an_expired_token_is_replaced_once() {
	let host = FakeHost::with([401, 202]);
	let mut worker = worker(host.clone());
	assert_eq!(block_on(worker.handle(invocation("a"))), Delivery::Accepted);
	assert_eq!(host.0.lock().unwrap().token_requests, 2);
}

#[test]
fn a_record_is_given_up_after_the_last_attempt() {
	let host = FakeHost::with([500, 500, 500]);
	let mut worker = worker(host.clone());
	assert!(matches!(
		block_on(worker.handle(invocation("a"))),
		Delivery::GaveUp(_)
	));
	assert_eq!(host.record_posts().len(), 3);
}

// --- the plugin ---------------------------------------------------------------

fn config() -> Config {
	serde_json::from_value(json!({
		"producerId": "example-gateway",
		"enforcementPointId": "example/gateway",
		"signingKey": { "value": "unused" },
		"executionAuthority": "https://as.example",
		"workloadId": "jwt.client_id",
		"action": "action",
		"authorizedBy": { "producerId": "decision.producer", "recordId": "decision.record" },
		"collector": {
			"url": "https://lock.example/trace",
			"tokenUrl": "https://as.example/token",
			"clientId": "gateway",
			"clientSecret": { "value": "unused" }
		}
	}))
	.unwrap()
}

fn value(value: &str) -> Expression {
	Expression::Fixed(Some(value.to_string()))
}

/// The plugin for `config`, each expression with the value it has for the
/// tool call below: the SDK's test host evaluates no CEL.
fn plugin_for(config: &Config) -> (TraceProducer, std::sync::Arc<Mutex<Vec<Invocation>>>) {
	let taken = std::sync::Arc::new(Mutex::new(Vec::new()));
	let sink = taken.clone();
	let mut plugin = TraceProducer::with_sink(
		config,
		Arc::new(move |invocation| {
			sink.lock().unwrap().push(invocation);
			true
		}),
		Vec::new(),
	)
	.unwrap();
	plugin.workload_id = value("research-agent");
	plugin.action = Some(value("Acme::Action::\"Read\""));
	if let Some(parent) = plugin.authorized_by.as_mut() {
		parent.producer_id = value("pdp-1");
		parent.record_id = value("0191f3a0-7b1e-7c2a-9d41-3a2f7b0c9d41");
	}
	(plugin, taken)
}

fn plugin() -> (TraceProducer, std::sync::Arc<Mutex<Vec<Invocation>>>) {
	plugin_for(&config())
}

fn tool_call_environment() -> TestEnvironment {
	let mut env = TestEnvironment::new();
	env
		.insert_property(["mcp", "methodName"], "tools/call")
		.unwrap();
	env
		.insert_property(["mcp", "tool", "name"], "account_info")
		.unwrap();
	env
		.insert_property(["mcp", "tool", "target"], "research")
		.unwrap();
	env
		.insert_property(["jwt", "iss"], "https://as.example")
		.unwrap();
	env.insert_property(["jwt", "jti"], "abc").unwrap();
	env
}

fn tool_call() -> TestRequest {
	// What a caller sends does not choose the execution.
	TestRequest::new(Method::POST, "/mcp")
		.header(
			HeaderName::from_static("traceparent"),
			HeaderValue::from_static("00-e90734e0a6aac930487159f29ab39dc7-00f067aa0ba902b7-01"),
		)
		.header(
			AUDIT_TRACE_ID,
			HeaderValue::from_static("chosen-by-the-caller"),
		)
}

#[test]
fn a_tool_call_is_recorded_when_its_response_ends() {
	let (plugin, taken) = plugin();
	let mut env = tool_call_environment();
	let action = block_on(env.run_request(&plugin, tool_call())).unwrap();
	let HttpRequestAction::Continue {
		response: ResponsePhase::Run(state),
	} = action
	else {
		panic!("a tool call runs the response phase");
	};
	let record_id = state.record_id.clone();
	assert_eq!(env.metadata()["recordId"], json!(record_id));

	let body = br#"{"jsonrpc":"2.0","id":1,"result":{"content":[],"isError":false}}"#;
	block_on(env.run_response(
		&plugin,
		state,
		TestResponse::new(StatusCode::OK).body(body.as_slice()),
	))
	.unwrap();
	// The body reaches the client unchanged.
	assert_eq!(env.response_body().as_ref(), body.as_slice());

	let taken = taken.lock().unwrap();
	assert_eq!(taken.len(), 1);
	let invocation = &taken[0];
	assert_eq!(invocation.record_id, record_id);
	assert_eq!(invocation.outcome, Outcome::Success);
	// The gateway minted the execution id, and sent it on with its authority.
	assert!(uuid::Uuid::parse_str(&invocation.trace_execution_id).is_ok());
	assert_eq!(
		env.metadata()["executionId"],
		json!(invocation.trace_execution_id)
	);
	let sent = env.request_headers();
	assert_eq!(
		sent[&AUDIT_TRACE_ID],
		invocation.trace_execution_id.as_str()
	);
	assert_eq!(sent[&AUDIT_EXECUTION_AUTHORITY], "https://as.example");
	assert_eq!(invocation.execution_authority, "https://as.example");
	assert_eq!(invocation.workload_id, "research-agent");
	assert_eq!(invocation.action, "Acme::Action::\"Read\"");
	assert_eq!(invocation.resource_type, DEFAULT_RESOURCE_TYPE);
	assert_eq!(
		invocation.mcp,
		Some(("research".into(), "account_info".into()))
	);
	assert_eq!(invocation.token.as_ref().unwrap().jti, "abc");
	assert_eq!(
		invocation.parent,
		Some(Parent {
			producer_id: "pdp-1".into(),
			record_id: "0191f3a0-7b1e-7c2a-9d41-3a2f7b0c9d41".into(),
			relationship_type: "authorized".into(),
		})
	);
}

#[test]
fn a_call_that_returned_an_error_is_not_recorded_unless_asked_for() {
	let refused = br#"{"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"text","text":"refused"}],"isError":true}}"#;
	for (record_failures, expected) in [(None, 0), (Some(true), 1)] {
		let mut config = config();
		config.record_failures = record_failures;
		let (plugin, taken) = plugin_for(&config);
		let mut env = tool_call_environment();
		let HttpRequestAction::Continue {
			response: ResponsePhase::Run(state),
		} = block_on(env.run_request(&plugin, tool_call())).unwrap()
		else {
			panic!("a tool call runs the response phase");
		};
		block_on(env.run_response(
			&plugin,
			state,
			TestResponse::new(StatusCode::OK).body(refused.as_slice()),
		))
		.unwrap();
		assert_eq!(env.response_body().as_ref(), refused.as_slice());
		let taken = taken.lock().unwrap();
		assert_eq!(taken.len(), expected);
		assert!(taken.iter().all(|i| i.outcome == Outcome::Failure));
	}
}

#[test]
fn other_requests_are_left_alone() {
	let (plugin, taken) = plugin();
	let mut env = tool_call_environment();
	env
		.insert_property(["mcp", "methodName"], "tools/list")
		.unwrap();
	let action = block_on(env.run_request(&plugin, tool_call())).unwrap();
	assert!(matches!(
		action,
		HttpRequestAction::Continue {
			response: ResponsePhase::Skip
		}
	));
	// A request that is not MCP at all has no `mcp` properties.
	let mut env = TestEnvironment::new();
	let action = block_on(env.run_request(&plugin, TestRequest::get("/"))).unwrap();
	assert!(matches!(
		action,
		HttpRequestAction::Continue {
			response: ResponsePhase::Skip
		}
	));
	assert!(taken.lock().unwrap().is_empty());
}

#[test]
fn no_record_is_signed_without_a_workload() {
	let (mut plugin, taken) = plugin();
	plugin.workload_id = Expression::Fixed(None);
	let mut env = tool_call_environment();
	let action = block_on(env.run_request(&plugin, tool_call())).unwrap();
	assert!(matches!(
		action,
		HttpRequestAction::Continue {
			response: ResponsePhase::Skip
		}
	));
	assert!(taken.lock().unwrap().is_empty());
}

#[test]
fn every_expression_is_known_when_the_plugin_is_created() {
	assert_eq!(
		TraceProducer::expressions(&config()),
		[
			"mcp.methodName",
			"mcp.tool.name",
			"mcp.tool.target",
			"jwt.iss",
			"jwt.jti",
			"jwt.client_id",
			"action",
			"decision.producer",
			"decision.record",
		]
	);
}

#[test]
fn the_gateway_is_the_execution_authority_unless_another_is_named() {
	let mut config = config();
	config.execution_authority = None;
	let plugin = TraceProducer::with_sink(&config, Arc::new(|_| true), Vec::new()).unwrap();
	assert_eq!(plugin.execution_authority, "example/gateway");
}

#[test]
fn an_execution_id_can_come_from_the_request_and_stay_off_the_wire() {
	let mut config = config();
	config.execution_id = Some("jwt.jti".into());
	config.propagate = Some(false);
	let (mut plugin, _) = plugin_for(&config);
	plugin.execution_id = Some(value("abc"));
	let mut env = tool_call_environment();
	let HttpRequestAction::Continue {
		response: ResponsePhase::Run(state),
	} = block_on(env.run_request(&plugin, tool_call())).unwrap()
	else {
		panic!("a tool call runs the response phase");
	};
	assert_eq!(state.trace_execution_id, "abc");
	let sent = env.request_headers();
	assert_eq!(sent[&AUDIT_TRACE_ID], "chosen-by-the-caller");
	assert!(sent.get(&AUDIT_EXECUTION_AUTHORITY).is_none());
}

#[test]
fn a_token_reference_needs_an_acceptable_issuer_and_an_id() {
	assert!(token_ref(Some("https://as.example".into()), Some("a".into()), "t").is_some());
	assert!(token_ref(Some("http://localhost:8080".into()), Some("a".into()), "t").is_some());
	assert!(token_ref(Some("http://as.example".into()), Some("a".into()), "t").is_none());
	assert!(token_ref(Some("https://as.example".into()), None, "t").is_none());
}
