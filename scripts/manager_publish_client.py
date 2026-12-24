#!/usr/bin/env python3
"""Update Manager position templates.

A successful POST writes the catalog, then Manager republishes every active
bound account automatically. Redis writes still go through Manager, not Exec Config.
"""

from __future__ import annotations

import argparse
import json
import math
import os
import sys
from pathlib import Path
from typing import Any, Dict, List, Optional
from urllib.error import HTTPError, URLError
from urllib.parse import quote, urljoin, urlparse
from urllib.request import Request, urlopen


# Two independent physical hosts. Never infer one from the other.
HOST_TARGETS = {
    "el01": "http://172.16.30.42:10041/manager/api/",
    "jp-meta": "http://13.115.227.29:4191/manager/api/",
}
ALLOWED_SIGNALS = (-2, -1, 0, 1, 2)


class ApiError(RuntimeError):
    def __init__(self, status: int, payload: Any) -> None:
        super().__init__(f"HTTP {status}")
        self.status = status
        self.payload = payload


def normalize_base_url(raw: str) -> str:
    value = str(raw or "").strip()
    parsed = urlparse(value)
    if parsed.scheme not in {"http", "https"} or not parsed.netloc:
        raise ValueError("--url must be an absolute http(s) URL")
    if parsed.query or parsed.fragment:
        raise ValueError("--url must not contain a query or fragment")
    return value.rstrip("/") + "/"


def resolve_base_url(*, url: Optional[str] = None, target: Optional[str] = None) -> str:
    url_value = str(url or "").strip() or None
    target_value = str(target or "").strip() or None
    if url_value and target_value:
        raise ValueError("--url and --target cannot be used together")
    if target_value:
        if target_value not in HOST_TARGETS:
            known = ", ".join(sorted(HOST_TARGETS))
            raise ValueError(f"--target must be one of {known}: {target_value}")
        return HOST_TARGETS[target_value]
    if url_value:
        return normalize_base_url(url_value)
    env_url = str(os.environ.get("MANAGER_API_URL") or "").strip()
    if env_url:
        return normalize_base_url(env_url)
    known = ", ".join(sorted(HOST_TARGETS))
    raise ValueError(
        f"choose a host with --target {known.replace(', ', ' or --target ')} "
        "(or pass --url / MANAGER_API_URL)"
    )


def api_url(base_url: str, path: str) -> str:
    return urljoin(normalize_base_url(base_url), path.lstrip("/"))


def decode_json(raw: bytes) -> Any:
    text = raw.decode("utf-8", errors="replace")
    try:
        return json.loads(text)
    except json.JSONDecodeError:
        return {"raw": text}


def request_json(
    base_url: str,
    path: str,
    *,
    method: str = "GET",
    payload: Optional[Dict[str, Any]] = None,
    token: Optional[str] = None,
    tokens: Optional[Dict[str, str]] = None,
    timeout: float = 5.0,
) -> Any:
    body = None
    headers = {"Accept": "application/json"}
    if token:
        headers["X-CTA-Publish-Token"] = token
    if tokens:
        headers["X-CTA-Publish-Tokens"] = json.dumps(tokens, separators=(",", ":"))
    if payload is not None:
        body = json.dumps(payload, ensure_ascii=False).encode("utf-8")
        headers["Content-Type"] = "application/json"
    request = Request(
        api_url(base_url, path),
        data=body,
        headers=headers,
        method=method,
    )
    try:
        with urlopen(request, timeout=timeout) as response:
            raw = response.read()
            if not raw:
                return {"ok": True, "http_status": response.status}
            return decode_json(raw)
    except HTTPError as exc:
        raise ApiError(exc.code, decode_json(exc.read())) from exc
    except URLError as exc:
        raise RuntimeError(f"request failed: {exc.reason}") from exc


def distinct_object(pairs: Any) -> Dict[str, Any]:
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError("duplicate JSON key")
        result[key] = value
    return result


def load_json_source(source: str) -> Dict[str, Any]:
    if source == "-":
        decoded = json.load(sys.stdin, object_pairs_hook=distinct_object)
    elif source.startswith("@"):
        path = source[1:]
        if not path:
            raise ValueError("JSON file path is empty")
        with Path(path).open("r", encoding="utf-8") as handle:
            decoded = json.load(handle, object_pairs_hook=distinct_object)
    else:
        decoded = json.loads(source, object_pairs_hook=distinct_object)
    if not isinstance(decoded, dict):
        raise ValueError("JSON must be an object")
    return decoded


def normalize_target(raw: Any, *, strict: bool = False) -> Dict[str, Any]:
    if raw == "clear":
        return {"qty": "clear", "signal": 0}
    if isinstance(raw, bool) or not isinstance(raw, (int, float, dict)):
        raise ValueError("each target must be a number or {qty, signal}")
    if isinstance(raw, (int, float)):
        qty = float(raw)
        signal = 0
    else:
        unknown = sorted(set(raw) - {"qty", "signal"})
        if unknown:
            raise ValueError(f"unknown target fields: {', '.join(unknown)}")
        if "qty" not in raw:
            raise ValueError("target.qty is required")
        if strict and raw["qty"] != "clear" and type(raw["qty"]) not in (int, float):
            raise ValueError("target.qty must be a number or clear")
        qty = "clear" if raw["qty"] == "clear" else float(raw["qty"])
        signal = 0 if raw.get("signal") is None else raw["signal"]
        if not strict:
            signal = int(signal)
    if qty != "clear" and not math.isfinite(qty):
        raise ValueError("target.qty must be finite")
    if type(signal) is not int or signal not in ALLOWED_SIGNALS:
        raise ValueError(f"signal must be one of {ALLOWED_SIGNALS}: {signal}")
    return {"qty": qty, "signal": signal}


def normalize_symbol(symbol: str) -> str:
    symbol = symbol.strip()
    if ":" in symbol:
        venue, asset = symbol.split(":", 1)
        return venue.lower() + ":" + asset.upper()
    return symbol.upper()


def normalize_position_payload(payload: Dict[str, Any], *, strict: bool = False) -> Dict[str, Any]:
    name = str(payload.get("strategy_name") or "").strip()
    if not name:
        raise ValueError("strategy_name is required")
    targets_in = payload.get("targets")
    if targets_in is None:
        targets_in = {}
    if not isinstance(targets_in, dict):
        raise ValueError("targets must be an object")
    targets = distinct_object(
        (normalize_symbol(symbol), normalize_target(target, strict=strict))
        for symbol, target in targets_in.items()
    )
    result = {
        "strategy_name": name,
        "targets": targets,
    }
    if "symbol_order_strategy_overrides" in payload:
        overrides = payload["symbol_order_strategy_overrides"]
        if not isinstance(overrides, dict) or not all(isinstance(v, str) for v in overrides.values()):
            raise ValueError("symbol_order_strategy_overrides must map symbols to template names")
        result["symbol_order_strategy_overrides"] = distinct_object(
            (normalize_symbol(symbol), value) for symbol, value in overrides.items()
        )
    minutes = payload.get("paced_twap_minutes")
    if minutes is not None:
        if type(minutes) is not int or not 1 <= minutes <= 60:
            raise ValueError("paced_twap_minutes must be an integer from 1 to 60")
        result["paced_twap_minutes"] = minutes
    return result


def normalize_batch_payload(payload: Dict[str, Any]) -> Dict[str, Any]:
    items = payload.get("strategies")
    if set(payload) != {"strategies"} or not isinstance(items, list) or not 1 <= len(items) <= 64:
        raise ValueError("expected an object with a strategies array of size 1 to 64")
    names = set()
    strategies = []
    for item in items:
        if (not isinstance(item, dict)
                or set(item) - {"strategy_name", "targets", "symbol_order_strategy_overrides",
                                "paced_twap_minutes"}
                or not isinstance(item.get("strategy_name"), str)
                or not isinstance(item.get("targets"), dict)):
            raise ValueError("each strategy requires strategy_name and an explicit targets object")
        strategy = normalize_position_payload(item, strict=True)
        name = strategy["strategy_name"]
        if name in names:
            raise ValueError("duplicate strategy_name in batch")
        names.add(name)
        strategies.append(strategy)
    return {"strategies": strategies}


def resolve_batch_tokens(payload: Dict[str, Any], token: Optional[str]) -> Optional[Dict[str, str]]:
    raw = os.environ.get("MANAGER_PUBLISH_TOKENS")
    if raw is None:
        return None
    if token:
        raise ValueError("use MANAGER_PUBLISH_TOKENS or one shared publish token, not both")
    try:
        tokens = json.loads(raw, object_pairs_hook=distinct_object)
    except ValueError:
        raise ValueError("invalid MANAGER_PUBLISH_TOKENS") from None
    names = {item["strategy_name"] for item in payload["strategies"]}
    if (not isinstance(tokens, dict) or not tokens or not set(tokens) <= names
            or not all(isinstance(value, str) and value.strip() for value in tokens.values())):
        raise ValueError("MANAGER_PUBLISH_TOKENS must map requested strategy names to tokens")
    return tokens


def print_json(payload: Any, *, stream: Any = sys.stdout) -> None:
    json.dump(payload, stream, ensure_ascii=False, indent=2, sort_keys=True)
    stream.write("\n")


def position_path(strategy_name: Optional[str] = None) -> str:
    if strategy_name is None:
        return "catalog/position-strategies"
    name = strategy_name.strip()
    if not name:
        raise ValueError("strategy_name must not be empty")
    return f"catalog/position-strategies/{quote(name, safe='')}"


def bindings_path(source_id: str) -> str:
    source = source_id.strip()
    if not source:
        raise ValueError("source_id must not be empty")
    return f"catalog/accounts/{quote(source, safe='')}"


def contract_leverage_path(source_id: str) -> str:
    source = source_id.strip()
    if not source:
        raise ValueError("source_id must not be empty")
    return f"catalog/accounts/{quote(source, safe='')}/contract-leverage"


def publish_path(source_id: str, binding_name: str) -> str:
    source = source_id.strip()
    binding = binding_name.strip()
    if not source or not binding:
        raise ValueError("source_id and binding_name are required")
    return (
        f"catalog/accounts/{quote(source, safe='')}"
        f"/bindings/{quote(binding, safe='')}/publish"
    )


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Update Manager position templates",
        formatter_class=argparse.RawDescriptionHelpFormatter,
        epilog="""Examples:
  %(prog)s --target el01 get-position
  %(prog)s --target jp-meta get-position CTA_SK_C40V6PosT1_LXY_filter_Position
  %(prog)s --target el01 put-position @cta.json
  %(prog)s --target el01 put-positions @batch.json
  %(prog)s --target jp-meta put-position '{"strategy_name":"CTA_A","targets":{"BTCUSDT":-0.006}}'
  %(prog)s --target el01 get-bindings binance_exec_trade01
  %(prog)s --target jp-meta get-contract-leverage binance_exec_trade01 BTCUSDT
  %(prog)s --target el01 set-contract-leverage binance_exec_trade01 BTCUSDT 5
  %(prog)s --target jp-meta get-acquisition-cost --start-ms 1755648000000 --end-ms 1755734400000
  %(prog)s --target el01 publish binance_exec_trade01 CTA_SK_C40V6PosT1_LXY_filter_Position

el01 and jp-meta are independent physical hosts. --target selects one of them.
Do not publish to one host and expect the other to change.

put-position writes the catalog and automatically republishes every active
bound account. qty is scaled by that account's shares; signal is copied unchanged.
Manager writes Redis on a reconnecting long connection, confirms the value is
readable, then notifies exec-pre-trade; the 30s Redis poll remains the fallback
if notify is lost.
The optional publish command only republishes one existing binding.

Add "paced_twap_minutes": 1..60 beside targets to run every futures target of
this push as Paced TWAP over that many minutes. Unfinished quantity restarts
over the new duration when it changes. Send it on every push that needs it:
omitting it returns to the bound order templates. Cash targets keep them.

put-positions sends one {"strategies":[{"strategy_name":"A","targets":{"BTCUSDT":1}}, ...]}
request for existing strategies. Use a shared token or MANAGER_PUBLISH_TOKENS
(JSON object mapping strategy names to tokens); never put tokens in the targets.

put-position is gated per strategy: an admin/authorized session or the
strategy's own publish token each suffice. Send the token via --token /
MANAGER_PUBLISH_TOKEN as X-CTA-Publish-Token; strategies without a configured
token keep the legacy open push.
""",
    )
    parser.add_argument(
        "--target",
        choices=sorted(HOST_TARGETS),
        help="Independent host stack: el01 or jp-meta",
    )
    parser.add_argument(
        "--url",
        help="Manager API base URL. Mutually exclusive with --target. "
        "Also accepted as MANAGER_API_URL.",
    )
    parser.add_argument(
        "--token",
        help="Strategy publish token sent as X-CTA-Publish-Token. Required "
        "only when the strategy has a token configured. Also accepted as "
        "MANAGER_PUBLISH_TOKEN.",
    )
    parser.add_argument("--timeout", type=float, default=5.0)
    commands = parser.add_subparsers(dest="command", required=True)

    get_parser = commands.add_parser("get-position", help="GET position strategy JSON")
    get_parser.add_argument("strategy_name", nargs="?", help="omit to list all")

    put_parser = commands.add_parser(
        "put-position",
        help="POST position JSON; Manager republishes every active bound account",
    )
    put_parser.add_argument(
        "json",
        help="inline JSON, @path/to/file.json, or - for stdin",
    )
    batch_parser = commands.add_parser(
        "put-positions", help="POST a batch of existing strategies in one request",
    )
    batch_parser.add_argument("json", help="inline JSON, @path/to/file.json, or - for stdin")

    bind_parser = commands.add_parser("get-bindings", help="GET account studio / bindings")
    bind_parser.add_argument("source_id")

    get_contract_parser = commands.add_parser(
        "get-contract-leverage",
        help="GET one symbol's live exchange contract leverage",
    )
    get_contract_parser.add_argument("source_id")
    get_contract_parser.add_argument("symbol")

    contract_parser = commands.add_parser(
        "set-contract-leverage",
        help="PUT one symbol's exchange contract leverage",
    )
    contract_parser.add_argument("source_id")
    contract_parser.add_argument("symbol")
    contract_parser.add_argument("contract_leverage", type=int)

    cost_parser = commands.add_parser(
        "get-acquisition-cost",
        help="GET actual vs five complete 1m VWAPs; last 30 days only",
    )
    cost_parser.add_argument("--start-ms", type=int)
    cost_parser.add_argument("--end-ms", type=int)
    cost_parser.add_argument("--source-id")
    cost_parser.add_argument("--strategy-name")

    publish_parser = commands.add_parser(
        "publish",
        help="Republish one existing account binding to Exec Redis",
    )
    publish_parser.add_argument("source_id")
    publish_parser.add_argument("binding_name")
    return parser


def find_position(payload: Any, strategy_name: str) -> Dict[str, Any]:
    if isinstance(payload, dict) and payload.get("strategy_name") == strategy_name:
        return payload
    if isinstance(payload, list):
        for item in payload:
            if isinstance(item, dict) and item.get("strategy_name") == strategy_name:
                return item
    raise RuntimeError(f"position strategy was not found: {strategy_name}")


def resolve_token(*, token: Optional[str] = None) -> Optional[str]:
    value = str(token or "").strip() or str(
        os.environ.get("MANAGER_PUBLISH_TOKEN") or ""
    ).strip()
    return value or None


def run(args: argparse.Namespace) -> int:
    base_url = resolve_base_url(url=args.url, target=args.target)
    token = resolve_token(token=args.token)
    if args.command == "get-position":
        response = request_json(
            base_url,
            position_path(),
            token=token,
            timeout=args.timeout,
        )
        if args.strategy_name:
            response = find_position(response, args.strategy_name.strip())
    elif args.command == "put-position":
        response = request_json(
            base_url,
            position_path(),
            method="POST",
            payload=normalize_position_payload(load_json_source(args.json)),
            token=token,
            timeout=args.timeout,
        )
    elif args.command == "put-positions":
        payload = normalize_batch_payload(load_json_source(args.json))
        response = request_json(
            base_url,
            position_path() + "/batch",
            method="POST",
            payload=payload,
            token=token,
            tokens=resolve_batch_tokens(payload, token),
            timeout=args.timeout,
        )
    elif args.command == "get-bindings":
        response = request_json(
            base_url,
            bindings_path(args.source_id),
            token=token,
            timeout=args.timeout,
        )
    elif args.command == "get-contract-leverage":
        response = request_json(
            base_url,
            f"{contract_leverage_path(args.source_id)}?symbol={quote(args.symbol)}",
            token=token,
            timeout=args.timeout,
        )
    elif args.command == "set-contract-leverage":
        response = request_json(
            base_url,
            contract_leverage_path(args.source_id),
            method="PUT",
            payload={
                "symbol": args.symbol,
                "contract_leverage": args.contract_leverage,
            },
            token=token,
            timeout=args.timeout,
        )
    elif args.command == "get-acquisition-cost":
        params = []
        if args.start_ms is not None:
            params.append(f"startMs={int(args.start_ms)}")
        if args.end_ms is not None:
            params.append(f"endMs={int(args.end_ms)}")
        if args.source_id:
            params.append(f"sourceIds={quote(args.source_id)}")
        if args.strategy_name:
            params.append(f"strategyName={quote(args.strategy_name)}")
        query = f"?{'&'.join(params)}" if params else ""
        response = request_json(
            base_url,
            f"catalog/acquisition-cost{query}",
            token=token,
            timeout=max(args.timeout, 30.0),
        )
    else:
        response = request_json(
            base_url,
            publish_path(args.source_id, args.binding_name),
            method="POST",
            token=token,
            timeout=args.timeout,
        )
    print_json(response)
    return 0


def main(argv: Optional[List[str]] = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    if args.timeout <= 0:
        parser.error("--timeout must be > 0")
    try:
        return run(args)
    except ApiError as exc:
        print_json(
            {"ok": False, "http_status": exc.status, "response": exc.payload},
            stream=sys.stderr,
        )
    except (OSError, RuntimeError, ValueError, OverflowError) as exc:
        print_json({"ok": False, "error": str(exc)}, stream=sys.stderr)
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
