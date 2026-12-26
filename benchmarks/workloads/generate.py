"""Deterministic JSON dataset generator for the JSONata benchmark suite."""

from __future__ import annotations

import json
import random
from pathlib import Path
from typing import Any

SEED = 20250101

CATEGORIES = (
    "electronics",
    "home",
    "outdoors",
    "audio",
    "accessories",
    "office",
    "fitness",
    "lighting",
)

ADJECTIVES = (
    "Compact",
    "Ergonomic",
    "Wireless",
    "Modular",
    "Portable",
    "Precision",
    "Thermal",
    "Acoustic",
    "Ceramic",
    "Titanium",
    "Anodized",
    "Carbon",
)

NOUNS = (
    "Dock",
    "Monitor",
    "Lamp",
    "Keyboard",
    "Speaker",
    "Thermos",
    "Backpack",
    "Tripod",
    "Router",
    "Headset",
    "Charger",
    "Sensor",
)

TAGS = (
    "featured",
    "bestseller",
    "eco",
    "pro",
    "compact",
    "warranty-2y",
    "new-arrival",
    "refurb-eligible",
    "bundle",
    "limited",
)

DISCOUNTS = (0.0, 0.05, 0.1, 0.15, 0.2, 0.25)


def _near_half_tie(value: float, decimals: int) -> bool:
    scaled = value * (10**decimals)
    frac = abs(scaled - round(scaled))
    return abs(frac - 0.5) < 1e-3


def _build_catalog(count: int, seed_offset: int) -> dict[str, Any]:
    rng = random.Random(SEED + seed_offset)
    products: list[dict[str, Any]] = []

    for idx in range(1, count + 1):
        adj = ADJECTIVES[rng.randrange(len(ADJECTIVES))]
        noun = NOUNS[rng.randrange(len(NOUNS))]
        category = CATEGORIES[rng.randrange(len(CATEGORIES))]
        discount = DISCOUNTS[rng.randrange(len(DISCOUNTS))]
        price = round(rng.uniform(12.0, 480.0), 2)
        stock = rng.randint(0, 150)

        # Avoid floating-point midpoint ties in price * (1 - discount) and price * stock
        # so cross-engine $round(..., 2) comparisons do not hinge on tie-breaking modes.
        while _near_half_tie(price * (1.0 - discount), 2) or _near_half_tie(
            price * stock, 2
        ):
            price = round(price + 0.01, 2)

        in_stock = stock > 0 and rng.random() < 0.78
        if not in_stock:
            stock = 0

        rating = round(rng.uniform(2.5, 5.0), 1)
        tag_count = rng.randint(1, 4)
        tags = rng.sample(TAGS, k=tag_count)

        products.append(
            {
                "sku": f"SKU-{idx:04d}",
                "name": f"{adj} {noun} {idx}",
                "category": category,
                "price": price,
                "discount": discount,
                "stock": stock,
                "inStock": in_stock,
                "rating": rating,
                "tags": tags,
            }
        )

    # Ensure average rating rounded to 3 decimals is also well away from a half-tie.
    avg_rating = sum(p["rating"] for p in products) / len(products)
    if _near_half_tie(avg_rating, 3):
        products[0]["rating"] = round(min(5.0, products[0]["rating"] + 0.1), 1)

    return {"store": "acme", "products": products}


def _build_security_event() -> dict[str, Any]:
    rng = random.Random(SEED + 9001)
    audit_entries = []
    for i in range(12):
        audit_entries.append(
            {
                "step": i + 1,
                "component": f"policy-engine-{i % 4}",
                "ruleId": f"RULE-IAM-{1000 + i}",
                "decision": "allow" if i % 3 != 0 else "audit",
                "latencyMs": round(rng.uniform(0.4, 12.8), 2),
                "attributes": {
                    "region": "us-east-1" if i % 2 == 0 else "eu-west-1",
                    "principalType": "assumed-role",
                    "sessionDurationSec": 3600,
                    "mfaVerified": True,
                },
            }
        )

    return {
        "schemaVersion": "2.4",
        "eventId": "evt-01J9Z4K8M2N7Q5R3V6W8X9Y0AB",
        "timestamp": "2025-01-15T14:22:09.418Z",
        "source": "iam.audit.acme.example",
        "environment": "production",
        "actor": {
            "id": "usr_0192837465",
            "email": "admin@acme.example",
            "displayName": "Platform Security Admin",
            "role": "security-admin",
            "groups": ["platform-admins", "secops", "break-glass"],
            "mfa": {"enabled": True, "method": "webauthn", "ageSeconds": 412},
            "ipAddress": "198.51.100.42",
            "asn": 64512,
            "geo": {"country": "US", "region": "CA", "city": "San Francisco"},
        },
        "event": {
            "type": "iam.policy.update",
            "category": "configuration",
            "severity": "high",
            "status": 200,
            "outcome": "success",
            "riskScore": 84,
            "correlationId": "corr-9b8f3c1e-7a2d-4c5b-9f10-3e4d5a6b7c8d",
        },
        "request": {
            "method": "PUT",
            "path": "/api/v2/organizations/acme/policies/pol_prod_admin",
            "protocol": "HTTP/2.0",
            "contentLength": 1482,
            "headers": {
                "host": "api.acme.example",
                "user-agent": "acme-cli/3.14.2 (darwin; arm64)",
                "accept": "application/json",
                "content-type": "application/json; charset=utf-8",
                "x-request-id": "req-7c3d2e1f-5a4b-4c6d-8e9f-0a1b2c3d4e5f",
                "x-forwarded-for": "198.51.100.42, 203.0.113.19",
                "x-trace-id": "4bf92f3577b34da6a3ce929d0e0e4736",
                "x-client-region": "us-west-2",
            },
        },
        "metadata": {
            "collector": "edge-telemetry-v4",
            "ingestHost": "ingest-usw2-07.internal",
            "pipelineVersion": "2025.01.12",
            "partition": 14,
            "offset": 98421055,
            "retentionDays": 365,
            "compliance": ["SOC2", "ISO27001", "PCI-DSS"],
            "labels": {
                "service": "identity-control-plane",
                "tier": "critical",
                "owner": "team-security",
                "costCenter": "CC-4100",
            },
        },
        "tags": [
            "security",
            "iam",
            "privileged-action",
            "production",
            "policy-change",
            "audited",
        ],
        "payload": {
            "resource": {
                "type": "iam_policy",
                "id": "pol_prod_admin",
                "arn": "arn:acme:iam::123456789012:policy/prod-admin",
                "previousVersion": 17,
                "newVersion": 18,
            },
            "diff": {
                "addedStatements": [
                    {
                        "sid": "AllowReadAuditLogs",
                        "effect": "Allow",
                        "actions": ["audit:GetEvents", "audit:ListStreams"],
                        "resources": ["arn:acme:audit::123456789012:stream/*"],
                    }
                ],
                "removedStatements": [],
                "modifiedConditions": [
                    {
                        "key": "acme:MultiFactorAuthAge",
                        "before": 1800,
                        "after": 900,
                    }
                ],
            },
            "evaluationTrace": audit_entries,
        },
    }


def _build_tiny() -> dict[str, Any]:
    return {"a": 17, "b": 23, "c": 4}


def _build_deep_nested() -> dict[str, Any]:
    node: dict[str, Any] = {"value": 42, "tag": "leaf"}
    for depth in range(12, 0, -1):
        node = {
            f"l{depth}": node,
            "level": depth,
            "sibling": f"node-{depth}",
        }
    return node


def _build_timestamps(count: int) -> dict[str, Any]:
    rng = random.Random(SEED + 3003)
    regions = ("us-east-1", "us-west-2", "eu-west-1", "ap-northeast-1")
    tiers = ("gold", "silver", "bronze")
    events: list[dict[str, Any]] = []
    for i in range(count):
        day = 1 + (i % 28)
        hour = (i * 7) % 24
        minute = (i * 13) % 60
        second = (i * 19) % 60
        region = regions[i % len(regions)]
        tier = tiers[rng.randrange(len(tiers))]
        events.append(
            {
                "id": f"ev-{i + 1:04d}",
                "ts": f"2025-03-{day:02d}T{hour:02d}:{minute:02d}:{second:02d}.000Z",
                "meta": f"  region={region}|tier={tier}|code=C{100 + i}  ",
            }
        )
    return {"events": events}


def _build_tree(depth: int) -> dict[str, Any]:
    rng = random.Random(SEED + 4004)

    def make_node(d: int, idx: int) -> dict[str, Any]:
        val = rng.randint(1, 100)
        if d == 0:
            return {"id": f"n-{d}-{idx}", "val": val, "children": []}
        return {
            "id": f"n-{d}-{idx}",
            "val": val,
            "children": [make_node(d - 1, idx * 2), make_node(d - 1, idx * 2 + 1)],
        }

    return make_node(depth, 0)


def _build_large_event_tail() -> dict[str, Any]:
    rng = random.Random(SEED + 7007)
    base = _build_security_event()
    records = []
    for i in range(240):
        records.append(
            {
                "seq": i,
                "component": f"edge-worker-{i % 16}",
                "ruleId": f"RULE-AUDIT-{2000 + i}",
                "decision": "allow" if i % 4 != 0 else "audit",
                "latencyMs": round(rng.uniform(0.2, 25.0), 2),
                "message": f"evaluated policy statement {i} for principal session token",
                "tags": ["audit", "telemetry", f"shard-{i % 8}"],
            }
        )
    # Put the fields used by the filter after the records to exercise late lookups.
    return {
        "schemaVersion": base["schemaVersion"],
        "eventId": base["eventId"],
        "timestamp": base["timestamp"],
        "payload": {
            "resource": base["payload"]["resource"],
            "records": records,
        },
        "request": base["request"],
        "metadata": base["metadata"],
        "actor": base["actor"],
        "event": base["event"],
    }


def generate_datasets(out_dir: Path) -> None:
    out_dir.mkdir(exist_ok=True)
    datasets: list[tuple[str, Any]] = [
        ("tiny.json", _build_tiny()),
        ("deep_nested.json", _build_deep_nested()),
        ("catalog_100.json", _build_catalog(100, seed_offset=100)),
        ("catalog_500.json", _build_catalog(500, seed_offset=500)),
        ("event_security.json", _build_security_event()),
        ("timestamps_100.json", _build_timestamps(100)),
        ("tree_depth_6.json", _build_tree(6)),
        ("event_tail_64k.json", _build_large_event_tail()),
    ]
    for filename, payload in datasets:
        data = json.dumps(payload, separators=(",", ":"), ensure_ascii=False)
        (out_dir / filename).write_text(data + "\n", encoding="utf-8")
