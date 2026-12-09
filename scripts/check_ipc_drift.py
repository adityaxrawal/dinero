#!/usr/bin/env python3
"""IPC drift check: TypeScript payload types must not declare fields Rust never sends.

`src/lib/ipc.ts` re-declares every Rust payload by hand, so a field renamed or
removed in Rust still compiles in TypeScript and arrives as `undefined` (gap
audit 2026-12-09, F2/F19/F22). This check reads both sides and fails when an
interface in ipc.ts declares a field its Rust struct does not serialize.

Every interface in ipc.ts must be listed in CONTRACT: either the Rust struct it
mirrors, or the reason it cannot be checked (a `json!` payload, a UI-only type).
A new interface fails the check until it is classified.

Rust-only fields are allowed: the UI may ignore what it does not need.

Usage: python3 scripts/check_ipc_drift.py   (exit 1 on drift)
"""

from __future__ import annotations

import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
IPC_TS = ROOT / "src/lib/ipc.ts"
RUST = "src-tauri/src/"

# ipc.ts interface -> (Rust file under src-tauri/src/, struct name), or a string
# saying why it is not checked.
CONTRACT: dict[str, tuple[str, str] | str] = {
    "DashboardSummary": ("commands/data.rs", "DashboardSummary"),
    "UpcomingBill": ("commands/data.rs", "UpcomingBill"),
    "CategorySpend": ("commands/data.rs", "CategorySpend"),
    "SpendTrendPoint": ("commands/data.rs", "SpendTrendPoint"),
    "PendingReviewMetric": ("commands/data.rs", "PendingReviewMetric"),
    "CanonicalTransaction": ("db/transactions.rs", "TransactionsRow"),
    "TransactionObservation": ("db/transaction_observations.rs", "TransactionObservationsRow"),
    "MatchDecision": ("db/match_decisions.rs", "MatchDecisionsRow"),
    "ScanHealth": ("db/scan_health.rs", "ScanHealth"),
    "LearnedTemplate": ("db/templates.rs", "TemplateSummary"),
    "TransferOtherLeg": ("reconciliation/transfers.rs", "OtherLeg"),
    "TransactionDetailResponse": ("commands/mod.rs", "TransactionDetail"),
    "EmiInstallmentDetail": ("extraction/emi_detector.rs", "EmiInstallmentDetail"),
    "EmiGroupSummary": ("extraction/emi_detector.rs", "EmiGroupSummary"),
    "UnprocessedStatementEntry": ("commands/mod.rs", "UnprocessedEntry"),
    "AwaitingReviewEntry": ("commands/mod.rs", "DraftReviewEntry"),
    "StatementReparseProgress": "built with json! in commands/mod.rs",
    "UnprocessedStatementGroups": ("commands/mod.rs", "UnprocessedGroups"),
    "StatementCommitSummary": ("commands/mod.rs", "StatementCommitSummary"),
    "PollStatus": ("ingestion/polling.rs", "PollStatus"),
    "ActivityEntry": ("db/activity_log.rs", "ActivityEntry"),
    "SkippedEmail": ("commands/data.rs", "SkippedEmail"),
    "InstrumentRule": ("db/instrument_rules.rs", "InstrumentRule"),
    "DraftRow": ("statements/row_extractor.rs", "StatementRow"),
    "StatementDraft": "built with json! in statements_get_draft",
    "MissedLine": ("statements/row_extractor.rs", "MissedLine"),
    "DraftMetadataInput": "UI form type; ipc.ts maps it to DraftMetadataUpdate field by field",
    "ProcessingProgressPayload": "built with json! in emit_processing_progress",
    "CategoryRecord": ("db/categories.rs", "CategoriesRow"),
    "TagRecord": ("db/tags.rs", "TagsRow"),
    "TransactionRecord": ("commands/data.rs", "TransactionRecord"),
    "TransactionsPage": ("commands/data.rs", "TransactionsPage"),
    "TransactionListFilters": ("commands/data.rs", "TransactionListFilters"),
    "StatementRecord": ("commands/data.rs", "StatementRecord"),
    "ClusterMember": ("commands/data.rs", "ClusterMember"),
    "ClusterResolution": ("commands/mod.rs", "ClusterResolution"),
    "ClusterRecord": ("commands/data.rs", "ClusterRecord"),
    "UnassignedTransactionRecord": ("db/unassigned_transactions.rs", "UnassignedTransactionDetail"),
    "RecheckPreview": ("ingestion/recheck.rs", "RecheckPreview"),
    "RecheckSummary": ("ingestion/recheck.rs", "RecheckSummary"),
    "InstrumentRecord": ("commands/data.rs", "InstrumentRecord"),
    "DebugMetrics": ("commands/data.rs", "DebugMetrics"),
    "ReleaseReadinessLocalMetrics": ("commands/release_readiness.rs", "LocalMetrics"),
    "ReleaseReadinessSnapshot": ("commands/release_readiness.rs", "ReleaseReadinessSnapshot"),
    "BackendStatus": ("commands/data.rs", "BackendStatus"),
    "HealthReport": ("health.rs", "HealthReport"),
    "ConnectedAccountInfo": ("ingestion/oauth.rs", "ConnectedAccountInfo"),
    "CategoryBudget": ("commands/data.rs", "CategoryBudget"),
    "LlmModelInfo": ("llm_manager.rs", "LlmModelInfo"),
    "LlmHardwareInfo": ("commands/llm.rs", "HardwareRecommendation"),
    "MerchantCleanupSample": ("commands/merchant_cleanup.rs", "CleanupSample"),
    "MerchantCleanupBankBucket": ("commands/merchant_cleanup.rs", "BankBucket"),
    "MerchantCleanupPreview": ("commands/merchant_cleanup.rs", "CleanupPreview"),
    "MerchantCleanupProgress": ("commands/merchant_cleanup.rs", "CleanupProgressPayload"),
    "MerchantCleanupChange": ("db/merchant_cleanup.rs", "RunChange"),
    "MerchantCleanupRun": ("db/merchant_cleanup.rs", "RunDetail"),
    "SpendingLimits": ("commands/data.rs", "SpendingLimits"),
    "SystemWarningPayload": ("ipc/system_warnings.rs", "SystemWarningPayload"),
    "BackgroundTaskProgressPayload": ("background_tasks/indicator.rs", "TaskProgress"),
    "LicenseStatusResponse": ("licensing/commands.rs", "LicenseStatusResponse"),
    "LicenseActivateResponse": ("licensing/commands.rs", "LicenseActivateResponse"),
    "LicenseDeactivateResponse": ("licensing/commands.rs", "LicenseDeactivateResponse"),
    "LicenseRefreshResponse": ("licensing/commands.rs", "LicenseRefreshResponse"),
    "LearnedRule": ("db/field_rules.rs", "FieldRuleVariant"),
    "SenderBankOverride": ("db/sender_bank_overrides.rs", "SenderBankOverride"),
    "PdfPasswordSummary": ("db/pdf_passwords.rs", "PdfPasswordSummary"),
    "ConsentEventRecord": ("auth/consent.rs", "ConsentEventsRow"),
    "OnboardingStatus": ("commands/data.rs", "OnboardingStatus"),
    "ScanStatusResponse": ("ingestion/historical_scan.rs", "ScanStatusResponse"),
    "ScanProgressPayload": "built with json! in ingestion/historical_scan.rs",
}


def camel(name: str) -> str:
    head, *rest = name.split("_")
    return head + "".join(p[:1].upper() + p[1:] for p in rest)


def rust_fields(rel_file: str, struct: str) -> set[str] | None:
    """Serialized field names of a Rust struct, after serde renames.

    Handles `rename_all = "camelCase"`, `rename`, `skip`/`skip_serializing`
    and `flatten` (of a struct in the same file). None when not found.
    """
    text = (ROOT / RUST / rel_file).read_text()
    m = re.search(rf"pub(?:\(crate\))? struct {struct}\b[^{{;]*\{{(.*?)\n\}}", text, re.S)
    if not m:
        return None
    head = text[: m.start()].rsplit("\n\n", 1)[-1]  # attributes and docs above it
    to_camel = 'rename_all = "camelCase"' in head
    fields: set[str] = set()
    pending: list[str] = []
    for raw in m.group(1).split("\n"):
        line = raw.strip()
        if line.startswith("#["):
            pending.append(line)
            continue
        fm = re.match(r"pub (?:r#)?(\w+)\s*:\s*([^,]+)", line)
        if not fm:
            continue
        name, ty = fm.group(1), fm.group(2)
        attrs = " ".join(pending)
        pending = []
        if re.search(r"serde\([^)]*\bskip(?:_serializing)?\b(?!_)", attrs):
            continue
        if "flatten" in attrs:
            inner = re.search(r"(\w+)\s*>*\s*$", ty.strip())
            sub = rust_fields(rel_file, inner.group(1)) if inner else None
            if sub is None:
                print(f"  cannot follow #[serde(flatten)] on {struct}.{name}", file=sys.stderr)
            fields |= sub or set()
            continue
        rename = re.search(r'rename = "([^"]+)"', attrs)
        fields.add(rename.group(1) if rename else camel(name) if to_camel else name)
    return fields


def ts_interfaces() -> dict[str, set[str]]:
    text = IPC_TS.read_text()
    out = {}
    for m in re.finditer(r"^(?:export )?interface (\w+)[^{]*\{(.*?)\n\}", text, re.S | re.M):
        out[m.group(1)] = set(re.findall(r"^  (?:readonly )?(\w+)\??\s*:", m.group(2), re.M))
    return out


def main() -> int:
    problems = []
    interfaces = ts_interfaces()
    for name, ts in sorted(interfaces.items()):
        entry = CONTRACT.get(name)
        if entry is None:
            problems.append(f"{name}: not in CONTRACT; name its Rust struct or say why it is unchecked")
            continue
        if isinstance(entry, str):
            continue
        rel, struct = entry
        rust = rust_fields(rel, struct)
        if rust is None:
            problems.append(f"{name}: Rust struct {struct} not found in {RUST}{rel}")
            continue
        phantom = sorted(ts - rust)
        if phantom:
            problems.append(
                f"{name} declares {phantom}, which {struct} ({RUST}{rel}) never sends"
            )
    for name in sorted(set(CONTRACT) - set(interfaces)):
        problems.append(f"CONTRACT lists {name}, which ipc.ts no longer declares")

    if problems:
        print("IPC drift between src/lib/ipc.ts and the Rust payloads:")
        for p in problems:
            print(f"  - {p}")
        return 1
    checked = sum(1 for v in CONTRACT.values() if not isinstance(v, str))
    print(f"IPC contract OK: {checked} interfaces checked, {len(CONTRACT) - checked} unchecked by design.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
