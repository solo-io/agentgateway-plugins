#!/usr/bin/env bash
# End-to-end test: tool calls through a real gateway, to stand-ins for the MCP
# server and the TRACE collector (testdata/).
#
#   plugins/trace-producer/e2e.sh [agentgateway-binary]
set -euo pipefail
dir="$(cd "$(dirname "$0")" && pwd)"

if [ -z "${GATEWAY_URL:-}" ]; then
	free_port() { python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1]); s.close()'; }
	MCP_SERVER_PORT="$(free_port)"
	COLLECTOR_PORT="$(free_port)"
	export MCP_SERVER="http://127.0.0.1:${MCP_SERVER_PORT}" COLLECTOR="http://127.0.0.1:${COLLECTOR_PORT}"
	export MCP_SERVER_URL="${MCP_SERVER}/mcp"
	export TRACE_COLLECTOR_URL="${COLLECTOR}/trace" TRACE_TOKEN_URL="${COLLECTOR}/token"
	export COLLECTOR_CLIENT_ID='example-gateway' COLLECTOR_CLIENT_SECRET='test-secret'
	export TRACE_PRODUCER_CLIENT_SECRET="${COLLECTOR_CLIENT_SECRET}"
	# The producer's key: TEST 1 of RFC 8032 section 7.1, as PKCS#8 PEM.
	TRACE_PRODUCER_SIGNING_KEY="$(python3 -c '
import base64
seed = bytes.fromhex("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60")
der = bytes.fromhex("302e020100300506032b657004220420") + seed
print("-----BEGIN PRIVATE KEY-----\n%s\n-----END PRIVATE KEY-----" % base64.b64encode(der).decode())')"
	export TRACE_PRODUCER_SIGNING_KEY
	export COLLECTOR_PUBLIC_KEY='d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a'
	python3 "${dir}/testdata/mcp_server.py" "${MCP_SERVER_PORT}" &
	mcp_server=$!
	python3 "${dir}/testdata/collector.py" "${COLLECTOR_PORT}" &
	collector=$!
	trap 'kill "${mcp_server}" "${collector}" 2>/dev/null || true; wait "${mcp_server}" "${collector}" 2>/dev/null || true' EXIT
	for _ in $(seq 1 100); do
		curl -fsS "${MCP_SERVER}/calls" >/dev/null 2>&1 && curl -fsS "${COLLECTOR}/records" >/dev/null 2>&1 && break
		sleep 0.1
	done
	"${dir}/../../scripts/e2e.sh" trace-producer "$@"
	exit
fi

. "${dir}/../../scripts/e2e-lib.sh"

mcp() {
	req -H 'content-type: application/json' -H 'accept: application/json, text/event-stream' \
		-H 'x-agent: research-agent' "$@" /mcp
}
mcp -d '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"e2e","version":"1"}}}'
_e2e_desc="initialize "
expect_status 200
session=(-H "mcp-session-id: $(header_value mcp-session-id)" -H 'mcp-protocol-version: 2025-06-18')
mcp "${session[@]}" -d '{"jsonrpc":"2.0","method":"notifications/initialized"}'

# call <id> <tool>: a tool call that names an execution of its own.
call() {
	mcp "${session[@]}" -H 'audit-trace-id: from-the-caller' -H 'audit-execution-authority: the-caller' \
		-d "{\"jsonrpc\":\"2.0\",\"id\":$1,\"method\":\"tools/call\",\"params\":{\"name\":\"$2\",\"arguments\":{\"text\":\"hello\"}}}"
	_e2e_desc="tools/call $2 "
}
call 2 echo
expect_status 200
call 3 fail
expect_status 200
call 4 echo
expect_status 200
mcp "${session[@]}" -d '{"jsonrpc":"2.0","id":5,"method":"tools/list"}'
_e2e_desc="tools/list "
expect_status 200

# Records are submitted off the request path.
for _ in $(seq 1 100); do
	curl -fsS "${COLLECTOR}/records" >"${_e2e_dir}/collector"
	python3 -c 'import json, sys; c = json.load(open(sys.argv[1])); sys.exit(0 if len(c["records"]) + len(c["refused"]) >= 2 else 1)' "${_e2e_dir}/collector" && break
	sleep 0.1
done
curl -fsS "${MCP_SERVER}/calls" >"${_e2e_dir}/calls"

# check <description> <Python expression over records, refused, signatures, calls>
check() {
	if python3 -c '
import json, sys
collector = json.load(open(sys.argv[1]))
records, refused, signatures = collector["records"], collector["refused"], collector["signatures"]
calls = json.load(open(sys.argv[2]))["calls"]
traces = [r["trace"] for r in records]
sys.exit(0 if eval(sys.argv[3]) else 1)' "${_e2e_dir}/collector" "${_e2e_dir}/calls" "$2" 2>/dev/null; then
		_e2e_pass "$1"
	else
		_e2e_fail "$1"
	fi
}
_e2e_desc="collector: "
check 'one record for each call the tool answered, none refused' 'len(records) == 2 and not refused'
check 'chain positions 1 and 2 of one chain' '[r["producer_chain"]["sequence_number"] for r in records] == [1, 2] and len({r["producer_chain"]["producer_chain_id"] for r in records}) == 1'
check 'CAPABILITY_INVOKED, outcome SUCCESS' 'all(t["event_kind"] == "CAPABILITY_INVOKED" and t["event"]["invocation"]["outcome"] == "SUCCESS" for t in traces)'
check 'workload, enforcement point and tool' 'all(t["subject"]["workload_id"] == "research-agent" and t["event"]["enforcement_point_id"] == "example/gateway" and t["event"]["mcp"]["tool"] == "echo" for t in traces)'
check 'the gateway is the execution authority' 'all(t["execution_authority"] == "example/gateway" for t in traces)'
if grep -q '"signatures": "verified"' "${_e2e_dir}/collector"; then
	_e2e_pass 'signatures verified with openssl'
else
	printf 'skip %ssignatures: this openssl does not verify Ed25519\n' "${_e2e_desc}"
fi
_e2e_desc="MCP server: "
check 'three tool calls arrived' '[c["tool"] for c in calls] == ["echo", "fail", "echo"]'
check 'each with the gateway as authority, and an execution id of its own' 'all(c["audit-execution-authority"] == "example/gateway" for c in calls) and len({c["audit-trace-id"] for c in calls}) == 3 and "from-the-caller" not in {c["audit-trace-id"] for c in calls}'
check 'the execution ids the records carry' '[c["audit-trace-id"] for c in calls if c["tool"] == "echo"] == [t["trace_execution_id"] for t in traces]'
finish
