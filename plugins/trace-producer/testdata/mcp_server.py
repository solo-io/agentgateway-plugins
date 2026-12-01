"""A minimal MCP server for the end-to-end test.

Tools: `echo` returns its text, `fail` returns a tool error.
GET /calls returns the headers each tools/call arrived with.

Usage: mcp_server.py <port>
"""
import json
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

TOOLS = [
    {"name": name, "description": description,
     "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}}
    for name, description in (("echo", "Returns the text"), ("fail", "Returns a tool error"))
]
calls = []


class Handler(BaseHTTPRequestHandler):
    def respond(self, status, obj=None):
        data = json.dumps(obj).encode() if obj is not None else b""
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        if self.path == "/calls":
            self.respond(200, {"calls": calls})
        else:
            self.respond(405)

    def do_DELETE(self):
        self.respond(200)

    def do_POST(self):
        message = json.loads(self.rfile.read(int(self.headers.get("Content-Length") or 0)) or b"{}")
        method, request_id = message.get("method"), message.get("id")
        if request_id is None:
            self.respond(202)
            return
        if method == "initialize":
            result = {"protocolVersion": message["params"].get("protocolVersion", "2025-06-18"),
                      "capabilities": {"tools": {}}, "serverInfo": {"name": "e2e", "version": "1"}}
        elif method == "tools/list":
            result = {"tools": TOOLS}
        elif method == "tools/call":
            params = message["params"]
            calls.append({"tool": params["name"], **{k.lower(): v for k, v in self.headers.items()}})
            text = (params.get("arguments") or {}).get("text", "")
            result = {"content": [{"type": "text", "text": text}], "isError": params["name"] == "fail"}
        else:
            self.respond(200, {"jsonrpc": "2.0", "id": request_id,
                               "error": {"code": -32601, "message": "method not found"}})
            return
        self.respond(200, {"jsonrpc": "2.0", "id": request_id, "result": result})

    def log_message(self, *args):
        pass


ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), Handler).serve_forever()
