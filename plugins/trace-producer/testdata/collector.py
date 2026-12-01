"""Stands in for a TRACE collector and its OAuth token endpoint.

POST /token    client-credentials grant, client_secret_basic or client_secret_post.
POST /trace    one record. Accepted (202) when the bearer token is one this
               server issued, the body is the record's canonical form, the
               Ed25519 signature verifies, and the record takes the next
               position in its chain. Refused (400) otherwise.
GET  /records  the accepted records, the refusals, and whether signatures
               were verified.

Signatures are verified with `openssl pkeyutl` (OpenSSL 3). Without it they are
reported as unchecked.

Usage: collector.py <port>
Environment: COLLECTOR_CLIENT_ID, COLLECTOR_CLIENT_SECRET, and
COLLECTOR_PUBLIC_KEY, the producer's Ed25519 public key in hex.
"""
import base64
import hashlib
import json
import os
import subprocess
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, unquote_plus

GENESIS = "sha256:" + "0" * 64
CLIENT = (os.environ["COLLECTOR_CLIENT_ID"], os.environ["COLLECTOR_CLIENT_SECRET"])
work = tempfile.mkdtemp(prefix="trace-collector.")
# SubjectPublicKeyInfo for an Ed25519 key: a fixed prefix, then the key.
spki = bytes.fromhex("302a300506032b6570032100") + bytes.fromhex(os.environ["COLLECTOR_PUBLIC_KEY"])
public_key = os.path.join(work, "producer.pub")
with open(public_key, "w") as f:
    f.write("-----BEGIN PUBLIC KEY-----\n%s\n-----END PUBLIC KEY-----\n" % base64.b64encode(spki).decode())

lock = threading.Lock()
tokens, records, refused, chains = set(), [], [], {}


def openssl(*args):
    try:
        return subprocess.run(("openssl",) + args, capture_output=True, timeout=10)
    except (OSError, subprocess.TimeoutExpired):
        return None


def can_verify():
    key = openssl("pkey", "-pubin", "-in", public_key, "-noout")
    usage = openssl("pkeyutl", "-help")
    return bool(key and key.returncode == 0 and usage and b"-rawin" in usage.stdout + usage.stderr)


VERIFIES = can_verify()


def canonical(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode()


def signature_verifies(record):
    signature = record["signature"]
    if len(signature) != 86:
        return False
    message, sigfile = os.path.join(work, "message"), os.path.join(work, "signature")
    with open(message, "wb") as f:
        f.write(canonical({k: v for k, v in record.items() if k != "signature"}))
    with open(sigfile, "wb") as f:
        f.write(base64.urlsafe_b64decode(signature + "=="))
    result = openssl("pkeyutl", "-verify", "-pubin", "-inkey", public_key, "-rawin", "-in", message, "-sigfile", sigfile)
    return bool(result and result.returncode == 0)


def refusal(body):
    """Why the record is refused, or None. Called with the lock held."""
    try:
        record = json.loads(body)
        chain = record["producer_chain"]
        if body != canonical(record):
            return "not_canonical"
        if record["producer"] != chain["producer_id"]:
            return "producer_mismatch"
        if VERIFIES and not signature_verifies(record):
            return "invalid_signature"
        sequence, previous = chains.get(chain["producer_chain_id"], (0, GENESIS))
        if chain["sequence_number"] != sequence + 1 or chain["prev_record_hash"] != previous:
            return "chain_position"
    except (ValueError, KeyError, TypeError):
        return "invalid_assertion"
    digest = "sha256:" + hashlib.sha256(body).hexdigest()
    chains[chain["producer_chain_id"]] = (chain["sequence_number"], digest)
    records.append(record)
    return None


class Handler(BaseHTTPRequestHandler):
    def respond(self, status, obj):
        data = json.dumps(obj).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def body(self):
        if "chunked" not in (self.headers.get("Transfer-Encoding") or "").lower():
            return self.rfile.read(int(self.headers.get("Content-Length") or 0))
        data = b""
        while True:
            size = int(self.rfile.readline().split(b";")[0].strip() or b"0", 16)
            if size == 0:
                self.rfile.readline()
                return data
            data += self.rfile.read(size)
            self.rfile.readline()

    def do_GET(self):
        with lock:
            self.respond(200, {"records": records, "refused": refused,
                               "signatures": "verified" if VERIFIES else "unchecked"})

    def do_POST(self):
        body = self.body()
        authorization = self.headers.get("Authorization", "")
        if self.path == "/token":
            form = parse_qs(body.decode(), keep_blank_values=True)
            if authorization.startswith("Basic "):
                client = tuple(unquote_plus(part) for part in base64.b64decode(authorization[6:]).decode().split(":", 1))
            else:
                client = (form.get("client_id", [""])[0], form.get("client_secret", [""])[0])
            if form.get("grant_type") != ["client_credentials"] or client != CLIENT:
                self.respond(401, {"error": "invalid_client"})
                return
            with lock:
                token = "token-%d" % (len(tokens) + 1)
                tokens.add(token)
            self.respond(200, {"access_token": token, "token_type": "Bearer", "expires_in": 300})
        elif self.path == "/trace":
            with lock:
                if authorization[7:] not in tokens or not authorization.startswith("Bearer "):
                    self.respond(401, {"error": "invalid_token"})
                    return
                reason = refusal(body)
                if reason:
                    refused.append(reason)
            if reason:
                self.respond(400, {"error": reason})
            else:
                self.respond(202, {"accepted": True, "content_digest": "sha256:" + hashlib.sha256(body).hexdigest()})
        else:
            self.respond(404, {"error": "not_found"})

    def log_message(self, *args):
        pass


ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), Handler).serve_forever()
