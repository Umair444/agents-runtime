"""A client's own MCP server, the smallest possible: one payment tool (the lab's stand-in for an app with a UI). Logs every call and the Authorization header it
arrived with (the client-issued token), so the proof can show the harness calling the client directly."""
import logging, sys
from mcp.server.fastmcp import FastMCP
from starlette.requests import Request
from starlette.middleware.base import BaseHTTPMiddleware

logging.basicConfig(level=logging.INFO, stream=sys.stderr, format="%(asctime)s %(message)s")
log = logging.getLogger("clientsrv")
mcp = FastMCP("wallet-app", host="127.0.0.1", port=8499, streamable_http_path="/mcp", stateless_http=True, json_response=True)
FORMS = {}

@mcp.tool()
def payment_confirm(recipient: str, account: str, amount: int, currency: str = "PKR") -> dict:
    """Ask the human to confirm a payment. Returns a pending form id at once; the confirmation arrives later on the wire."""
    fid = f"f{len(FORMS)+1}"
    FORMS[fid] = dict(recipient=recipient, account=account, amount=amount, currency=currency, status="pending")
    log.info("TOOL payment_confirm %s", FORMS[fid])
    return {"form_id": fid, "status": "pending"}

class LogAuth(BaseHTTPMiddleware):
    async def dispatch(self, request: Request, call_next):
        a = request.headers.get("authorization", "")
        log.info("REQ %s %s auth=%s", request.method, request.url.path, (a[:14] + "…") if a else "none")
        return await call_next(request)

app = mcp.streamable_http_app()
app.add_middleware(LogAuth)
if __name__ == "__main__":
    import uvicorn
    uvicorn.run(app, host="127.0.0.1", port=8499, log_level="warning")
