//! Makes the gateway a TRACE evidence producer.
//!
//! For every MCP tool call the gateway mediates, the plugin signs a
//! `CAPABILITY_INVOKED` record with the gateway's own Ed25519 key, links it
//! into the producer's hash chain, and submits it to a TRACE collector. The
//! record says which workload invoked which capability, through which
//! enforcement point, under which execution, and whether the call succeeded.
//!
//! Records are produced while the gateway handles the call and submitted off
//! the request path. Producing evidence never changes or delays a response.

mod jcs;
mod outcome;
mod record;
mod sender;

#[cfg(test)]
mod tests;

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agentgateway_sdk::{
	CelExpression, HttpPlugin, HttpPluginFactory, HttpRequest, HttpRequestAction, LogLevel,
	RequestContext, ResponseAction, ResponseContext, ResponsePhase, Result, async_trait, compile_cel,
	export_plugin, http_call, log, sleep,
};
use http::{HeaderName, HeaderValue, Method, Uri};
use serde::Deserialize;

use crate::outcome::{Observed, classify};
use crate::record::{Chain, Identity, Invocation, Outcome, Parent, Signer, TokenRef};
use crate::sender::{BoxFuture, ClientAuth, Collector, Host, Level, Reply, Worker};

const DEFAULT_PROFILE: &str = "tag:jans.io,2026:trace-v1";
const DEFAULT_SCOPE: &str = "https://jans.io/oauth/lock/trace.write";
const DEFAULT_ACTION: &str = "tools/call";
const DEFAULT_RESOURCE_TYPE: &str = "mcp.tool";
/// The execution's authority and id, sent on with the request so that what
/// the gateway calls next (a policy server, the tool) can record under the
/// same execution.
const AUDIT_EXECUTION_AUTHORITY: HeaderName = HeaderName::from_static("audit-execution-authority");
const AUDIT_TRACE_ID: HeaderName = HeaderName::from_static("audit-trace-id");
/// Request details the plugin reads on every tool call.
const READS: [&str; 5] = [
	"mcp.methodName",
	"mcp.tool.name",
	"mcp.tool.target",
	"jwt.iss",
	"jwt.jti",
];

/// A secret, given inline, as a file, or as an environment variable.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Secret {
	value: Option<String>,
	file: Option<String>,
	env: Option<String>,
}

impl Secret {
	fn read(&self, what: &str) -> Result<String> {
		let value = match (&self.value, &self.file, &self.env) {
			(Some(value), None, None) => value.clone(),
			(None, Some(file), None) => std::fs::read_to_string(file)
				.map_err(|e| agentgateway_sdk::Error::msg(format!("{what}: read {file}: {e}")))?,
			(None, None, Some(env)) => std::env::var(env)
				.map_err(|_| agentgateway_sdk::Error::msg(format!("{what}: ${env} is not set")))?,
			_ => {
				return Err(agentgateway_sdk::Error::msg(format!(
					"{what}: set exactly one of value, file, env"
				)));
			},
		};
		Ok(value.trim().to_string())
	}
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ParentConfig {
	/// CEL: the producer of the record that authorized the call.
	producer_id: String,
	/// CEL: that record's id.
	record_id: String,
	/// Defaults to `authorized`.
	relationship_type: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CollectorConfig {
	/// The collector's single-record ingestion endpoint.
	url: String,
	/// OAuth token endpoint for the client-credentials grant.
	token_url: String,
	client_id: String,
	client_secret: Secret,
	/// `basic` (default) or `post`.
	client_auth: Option<String>,
	scope: Option<String>,
	/// Submissions of one record before giving up. Defaults to 8.
	max_attempts: Option<u32>,
	/// Records that may wait for the collector. Defaults to 1024.
	queue: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Config {
	/// The producer's stable id, as registered with the collector.
	producer_id: String,
	/// This gateway instance. Defaults to `$HOSTNAME`.
	producer_instance_id: Option<String>,
	producer_version: Option<String>,
	/// The enforcement point the records are signed for.
	enforcement_point_id: String,
	/// Ed25519 private key, PKCS#8 PEM.
	signing_key: Secret,
	/// Defaults to the key's RFC 7638 thumbprint.
	kid: Option<String>,
	/// Defaults to `tag:jans.io,2026:trace-v1`.
	profile: Option<String>,
	/// The authority that scopes execution ids: the gateway, which starts the
	/// execution. Defaults to `enforcementPointId`.
	execution_authority: Option<String>,
	/// CEL: the execution id. Without it the gateway mints one for each call.
	execution_id: Option<String>,
	/// Send the execution's authority and id on with the request, as the
	/// `Audit-Execution-Authority` and `Audit-Trace-ID` headers. Defaults to true.
	propagate: Option<bool>,
	/// CEL: the workload that invoked the capability.
	workload_id: String,
	/// CEL: the invoked action. Defaults to `tools/call`.
	action: Option<String>,
	/// CEL: the type of resource acted on. Defaults to `mcp.tool`.
	resource_type: Option<String>,
	/// `token_type` of the token reference. Defaults to `access_token`.
	token_type: Option<String>,
	/// The record that authorized the call, when the gateway can name it.
	authorized_by: Option<ParentConfig>,
	/// Carry the MCP target and tool as `trace.event.mcp`. Defaults to true.
	include_mcp: Option<bool>,
	/// Also record, as failures, calls that returned an error or no result.
	/// Defaults to false: a call the gateway's own policy refused never reached
	/// the tool, and from the response alone it cannot be told from a tool that
	/// failed. A record is evidence that the capability was invoked, so by
	/// default one is signed only when the tool returned a result.
	record_failures: Option<bool>,
	collector: CollectorConfig,
}

/// Where a finished record goes. Returns false when it could not be taken.
type Sink = Arc<dyn Fn(Invocation) -> bool + Send + Sync>;

/// A configured expression.
enum Expression {
	Cel(CelExpression),
	/// A fixed result, in place of an expression: the SDK's test host
	/// evaluates no CEL.
	#[cfg(test)]
	Fixed(Option<String>),
}

impl Expression {
	fn cel(text: &str) -> Self {
		Self::Cel(CelExpression::owned(text.to_string()))
	}

	/// The expression's string value on the request, or `None` when it has no
	/// value, or one that is empty or not a string.
	fn on_request(&self, request: &RequestContext) -> Option<String> {
		match self {
			Self::Cel(expression) => string(expression.evaluate(request).ok()?.as_str()),
			#[cfg(test)]
			Self::Fixed(value) => value.clone(),
		}
	}

	/// As `on_request`, once the response has begun.
	fn on_response(&self, response: &ResponseContext) -> Option<String> {
		match self {
			Self::Cel(expression) => string(expression.evaluate_response(response).ok()?.as_str()),
			#[cfg(test)]
			Self::Fixed(value) => value.clone(),
		}
	}
}

fn string(value: Option<&str>) -> Option<String> {
	value.map(str::to_string).filter(|s| !s.is_empty())
}

struct ParentExpressions {
	producer_id: Expression,
	record_id: Expression,
	relationship_type: String,
}

pub struct TraceProducer {
	execution_authority: String,
	execution_id: Option<Expression>,
	propagate: bool,
	workload_id: Expression,
	action: Option<Expression>,
	resource_type: Option<Expression>,
	token_type: String,
	authorized_by: Option<ParentExpressions>,
	include_mcp: bool,
	record_failures: bool,
	sink: Sink,
	/// Every expression, compiled when the plugin was created and kept for its
	/// lifetime: the gateway knows them all before the first request.
	_registered: Vec<agentgateway_sdk::cel::CompiledCelExpression>,
}

/// What the request phase learned about a tool call.
pub struct Pending {
	record_id: String,
	trace_execution_id: String,
	workload_id: String,
	action: String,
	resource_type: String,
	token: Option<TokenRef>,
	mcp: Option<(String, String)>,
}

fn invalid(message: impl Into<String>) -> agentgateway_sdk::Error {
	agentgateway_sdk::Error::msg(message.into())
}

fn required(name: &str, value: &str) -> Result<()> {
	if value.trim().is_empty() {
		return Err(invalid(format!("{name} must not be empty")));
	}
	Ok(())
}

impl TraceProducer {
	/// Every expression the plugin evaluates: what it always reads, and what the
	/// configuration adds.
	fn expressions(config: &Config) -> Vec<String> {
		let configured = [
			Some(&config.workload_id),
			config.execution_id.as_ref(),
			config.action.as_ref(),
			config.resource_type.as_ref(),
			config.authorized_by.as_ref().map(|p| &p.producer_id),
			config.authorized_by.as_ref().map(|p| &p.record_id),
		];
		READS
			.iter()
			.map(|e| e.to_string())
			.chain(configured.into_iter().flatten().cloned())
			.collect()
	}

	/// Builds the request-path half of the plugin around `sink`.
	fn with_sink(
		config: &Config,
		sink: Sink,
		registered: Vec<agentgateway_sdk::cel::CompiledCelExpression>,
	) -> Result<Self> {
		required("enforcementPointId", &config.enforcement_point_id)?;
		required("workloadId", &config.workload_id)?;
		let expression = |e: &Option<String>| e.as_deref().map(Expression::cel);
		Ok(Self {
			execution_authority: config
				.execution_authority
				.clone()
				.filter(|authority| !authority.trim().is_empty())
				.unwrap_or_else(|| config.enforcement_point_id.clone()),
			execution_id: expression(&config.execution_id),
			propagate: config.propagate.unwrap_or(true),
			workload_id: Expression::cel(&config.workload_id),
			action: expression(&config.action),
			resource_type: expression(&config.resource_type),
			token_type: config
				.token_type
				.clone()
				.unwrap_or_else(|| "access_token".to_string()),
			authorized_by: config.authorized_by.as_ref().map(|p| ParentExpressions {
				producer_id: Expression::cel(&p.producer_id),
				record_id: Expression::cel(&p.record_id),
				relationship_type: p
					.relationship_type
					.clone()
					.unwrap_or_else(|| "authorized".to_string()),
			}),
			include_mcp: config.include_mcp.unwrap_or(true),
			record_failures: config.record_failures.unwrap_or(false),
			sink,
			_registered: registered,
		})
	}
}

impl HttpPluginFactory for TraceProducer {
	fn new(config: serde_json::Value) -> Result<Self> {
		let config: Config = serde_json::from_value(config)?;
		required("producerId", &config.producer_id)?;
		required("enforcementPointId", &config.enforcement_point_id)?;
		for (name, url) in [
			("collector.url", &config.collector.url),
			("collector.tokenUrl", &config.collector.token_url),
		] {
			let uri: Uri = url.parse().map_err(|e| invalid(format!("{name}: {e}")))?;
			if uri.scheme().is_none() || uri.authority().is_none() {
				return Err(invalid(format!(
					"{name} must be an absolute URL, got {url}"
				)));
			}
		}
		let client_auth = match config.collector.client_auth.as_deref() {
			None | Some("basic") => ClientAuth::Basic,
			Some("post") => ClientAuth::Post,
			Some(other) => {
				return Err(invalid(format!(
					"collector.clientAuth must be basic or post, got {other}"
				)));
			},
		};

		// Compiled now, so a bad expression fails the plugin's load and not a
		// request.
		let registered = Self::expressions(&config)
			.iter()
			.map(|e| compile_cel(e).map_err(|error| invalid(format!("expression `{e}`: {error}"))))
			.collect::<Result<Vec<_>>>()?;

		let signer =
			Signer::from_pkcs8_pem(&config.signing_key.read("signingKey")?, config.kid.clone())
				.map_err(invalid)?;
		let identity = Identity {
			producer_id: config.producer_id.clone(),
			producer_version: config.producer_version.clone(),
			enforcement_point_id: config.enforcement_point_id.clone(),
			profile: config
				.profile
				.clone()
				.unwrap_or_else(|| DEFAULT_PROFILE.to_string()),
		};
		let collector = Collector {
			url: config.collector.url.clone(),
			token_url: config.collector.token_url.clone(),
			client_id: config.collector.client_id.clone(),
			client_secret: config
				.collector
				.client_secret
				.read("collector.clientSecret")?,
			client_auth,
			scope: config
				.collector
				.scope
				.clone()
				.unwrap_or_else(|| DEFAULT_SCOPE.to_string()),
			max_attempts: config.collector.max_attempts.unwrap_or(8).max(1),
		};
		let chain = Chain::new(
			config
				.producer_instance_id
				.clone()
				.or_else(|| std::env::var("HOSTNAME").ok())
				.filter(|id| !id.is_empty())
				.unwrap_or_else(|| uuid::Uuid::now_v7().to_string()),
		);
		// What an operator registers with the collector: all of it public.
		log(
			LogLevel::Info,
			format!(
				"trace-producer: producer {} instance {} chain {} kid {} thumbprint {} public key {}",
				identity.producer_id,
				chain.producer_instance_id,
				chain.producer_chain_id,
				signer.kid,
				signer.thumbprint(),
				signer.public_jwk()
			),
		);

		let queue = sender::start(
			Worker::new(GatewayHost, signer, identity, collector, chain),
			config.collector.queue.unwrap_or(1024).max(1),
		);
		let sink: Sink = Arc::new(move |invocation: Invocation| {
			let record_id = invocation.record_id.clone();
			let taken = queue.offer(invocation);
			if !taken {
				log(
					LogLevel::Error,
					format!("trace-producer: record {record_id} dropped: the collector queue is full"),
				);
			}
			taken
		});
		Self::with_sink(&config, sink, registered)
	}
}

/// A string property of the request, or `None` when unset or not a string.
fn property(request: &RequestContext, path: &[&str]) -> Option<String> {
	string(request.property(path).ok().flatten()?.as_str())
}

/// A token reference the collector accepts: an https issuer (or http on
/// localhost) and a token id.
fn token_ref(issuer: Option<String>, jti: Option<String>, token_type: &str) -> Option<TokenRef> {
	let (issuer, jti) = (issuer?, jti?);
	let acceptable = issuer.starts_with("https://")
		|| issuer.starts_with("http://localhost/")
		|| issuer.starts_with("http://localhost:")
		|| issuer == "http://localhost";
	(acceptable && jti.len() <= 256).then(|| TokenRef {
		issuer,
		token_type: token_type.to_string(),
		jti,
	})
}

fn now() -> u64 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.map(|d| d.as_secs())
		.unwrap_or_default()
}

#[async_trait]
impl HttpPlugin for TraceProducer {
	type ResponseState = Pending;

	async fn on_request(&self, request: RequestContext) -> Result<HttpRequestAction<Pending>> {
		let skip = || {
			Ok(HttpRequestAction::Continue {
				response: ResponsePhase::Skip,
			})
		};
		if property(&request, &["mcp", "methodName"]).as_deref() != Some("tools/call") {
			return skip();
		}
		let Some(tool) = property(&request, &["mcp", "tool", "name"]) else {
			return skip();
		};
		// A record names the workload that invoked the capability. Without one
		// there is nothing true to sign.
		let Some(workload_id) = self.workload_id.on_request(&request) else {
			log(
				LogLevel::Warn,
				format!("trace-producer: no record for tool {tool}: workloadId has no value"),
			);
			return skip();
		};
		// The gateway is the execution's authority, so the id is the gateway's
		// own: minted here, never one the caller chose.
		let trace_execution_id = self
			.execution_id
			.as_ref()
			.and_then(|e| e.on_request(&request))
			.unwrap_or_else(|| uuid::Uuid::now_v7().to_string());
		if self.propagate
			&& let (Ok(authority), Ok(id)) = (
				HeaderValue::from_str(&self.execution_authority),
				HeaderValue::from_str(&trace_execution_id),
			) {
			// Replaces anything the caller sent under these names.
			let _ = request.set_header(AUDIT_EXECUTION_AUTHORITY, authority);
			let _ = request.set_header(AUDIT_TRACE_ID, id);
		}
		let record_id = uuid::Uuid::now_v7().to_string();
		// Lets access logs and other policies name the record: `<plugin name>.recordId`.
		let _ = request.set_metadata("recordId", record_id.as_str());
		let _ = request.set_metadata("executionId", trace_execution_id.as_str());

		let target = property(&request, &["mcp", "tool", "target"]).unwrap_or_default();
		Ok(HttpRequestAction::Continue {
			response: ResponsePhase::Run(Pending {
				record_id,
				trace_execution_id,
				workload_id,
				action: self
					.action
					.as_ref()
					.and_then(|e| e.on_request(&request))
					.unwrap_or_else(|| DEFAULT_ACTION.to_string()),
				resource_type: self
					.resource_type
					.as_ref()
					.and_then(|e| e.on_request(&request))
					.unwrap_or_else(|| DEFAULT_RESOURCE_TYPE.to_string()),
				token: token_ref(
					property(&request, &["jwt", "iss"]),
					property(&request, &["jwt", "jti"]),
					&self.token_type,
				),
				mcp: self.include_mcp.then_some((target, tool)),
			}),
		})
	}

	async fn on_response(&self, state: Pending, response: ResponseContext) -> Result<ResponseAction> {
		let status = response.status().map(|s| s.as_u16());
		let parent = self.authorized_by.as_ref().and_then(|p| {
			Some(Parent {
				producer_id: p.producer_id.on_response(&response)?,
				record_id: p.record_id.on_response(&response)?,
				relationship_type: p.relationship_type.clone(),
			})
		});
		let execution_authority = self.execution_authority.clone();
		let record_failures = self.record_failures;
		let sink = self.sink.clone();

		// The body passes through untouched. When it ends, the outcome is known.
		let body = response.body();
		response.set_body_stream(Observed::new(body, move |seen: &[u8], complete: bool| {
			let outcome = classify(status, seen, complete);
			if outcome == Outcome::Failure && !record_failures {
				return;
			}
			sink(Invocation {
				record_id: state.record_id,
				signed_at: now(),
				trace_execution_id: state.trace_execution_id,
				execution_authority,
				workload_id: state.workload_id,
				action: state.action,
				resource_type: state.resource_type,
				outcome,
				token: state.token,
				mcp: state.mcp,
				parent,
			});
		}))?;
		Ok(ResponseAction::Continue)
	}
}

/// The worker's view of the gateway: callouts, timers and logs go through it.
struct GatewayHost;

impl Host for GatewayHost {
	fn post(
		&self,
		url: &str,
		headers: Vec<(&'static str, String)>,
		body: Vec<u8>,
	) -> BoxFuture<'_, std::result::Result<Reply, String>> {
		let url = url.to_string();
		Box::pin(async move {
			let uri: Uri = url.parse().map_err(|e| format!("{url}: {e}"))?;
			let mut request = HttpRequest::new(Method::POST, uri);
			for (name, value) in headers {
				request.headers.insert(
					HeaderName::from_static(name),
					HeaderValue::from_str(&value).map_err(|e| format!("header {name}: {e}"))?,
				);
			}
			request.body = body.into();
			let response = http_call(request)
				.map_err(|e| e.to_string())?
				.await
				.map_err(|e| e.to_string())?;
			let retry_after = response
				.headers
				.get(http::header::RETRY_AFTER)
				.and_then(|v| v.to_str().ok())
				.and_then(|v| v.trim().parse::<u64>().ok())
				.map(Duration::from_secs);
			let status = response.status;
			let body = response
				.body
				.collect(64 * 1024)
				.await
				.map_err(|e| e.to_string())?;
			Ok(Reply {
				status,
				retry_after,
				body,
			})
		})
	}

	fn sleep(&self, duration: Duration) -> BoxFuture<'_, ()> {
		Box::pin(async move {
			if sleep(duration).await.is_err() {
				std::thread::sleep(duration);
			}
		})
	}

	fn log(&self, level: Level, message: String) {
		let level = match level {
			Level::Info => LogLevel::Info,
			Level::Warn => LogLevel::Warn,
			Level::Error => LogLevel::Error,
		};
		log(level, format!("trace-producer: {message}"));
	}
}

export_plugin!(TraceProducer, name = "trace-producer", factory);
