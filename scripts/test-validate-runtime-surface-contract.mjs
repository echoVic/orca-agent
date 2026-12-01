#!/usr/bin/env node

import assert from "node:assert/strict";
import { readdirSync, readFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

import * as validator from "./validate-runtime-surface-contract.mjs";

const {
  assertNoProductionRuntimeSurfaceSiblingGlobs,
  assertNoTuiOwnerTypeImportsFromTypes,
  parseManifestText,
  parseRuntimeSurfacePublicExports,
  parseSurfaceFacadeExports,
  unstableSurfaceReferenceLines,
  validateArtifactBundle,
  validateArtifactDigest,
  validateCurrentInventories,
  validateManifestStructure,
  validateNoLegacyInteractionSymbols,
  validateRuntimeSurfaceContract,
} = validator;

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const manifestPath = path.join(
  repoRoot,
  "docs/superpowers/specs/2026-07-21-runtime-owned-typed-surface-private-contract.manifest.json",
);
const digestPath = path.join(
  repoRoot,
  "docs/superpowers/specs/2026-07-21-runtime-owned-typed-surface-private-contract.digest.json",
);
const baseline = JSON.parse(readFileSync(manifestPath, "utf8"));
const productionMutationSites = [
  ...validator.scanTuiMutationEntrypoints({ repoRoot }),
];

function cloneManifest() {
  return structuredClone(baseline);
}

function expectFailure(label, run, pattern) {
  assert.throws(run, pattern, label);
}

function validateCandidate(manifest) {
  return validateManifestStructure(manifest, { reviewedManifest: baseline });
}

function expectReviewedDrift(label, mutate) {
  const manifest = cloneManifest();
  mutate(manifest);
  expectFailure(label, () => validateCandidate(manifest), /reviewed manifest .* drift/);
}

expectFailure(
  "wildcard runtime-surface exports are rejected",
  () => parseRuntimeSurfacePublicExports("pub use commands::*;"),
  /public exports must be explicit.*commands::\*/,
);

assert.deepEqual(
  parseRuntimeSurfacePublicExports(
    "pub use commands::{AdmissionOutput, SurfaceCommand};\npub use store::{SurfaceStore};",
  ),
  {
    commands: ["AdmissionOutput", "SurfaceCommand"],
    store: ["SurfaceStore"],
  },
);
assert.deepEqual(parseRuntimeSurfacePublicExports("pub use host::RuntimeHost;"), {
  host: ["RuntimeHost"],
});
assert.deepEqual(
  parseRuntimeSurfacePublicExports("pub use commands::{SurfaceCommand, AdmissionOutput};"),
  { commands: ["AdmissionOutput", "SurfaceCommand"] },
  "export inventory is independent of Rust import formatting",
);
expectFailure(
  "normalizing export order must not hide duplicate identifiers",
  () => parseRuntimeSurfacePublicExports("pub use host::{RuntimeHost, RuntimeHost};"),
  /duplicate/,
);
assert.deepEqual(
  parseSurfaceFacadeExports(
    "pub mod surface { pub use crate::runtime_surface::{SurfaceCursor, SurfaceEvent}; }",
  ),
  ["SurfaceCursor", "SurfaceEvent"],
);
expectFailure(
  "wildcard surface facade exports are rejected",
  () => parseSurfaceFacadeExports("pub use crate::runtime_surface::*;"),
  /facade exports must be explicit/,
);

expectFailure(
  "production sibling globs are rejected",
  () => assertNoProductionRuntimeSurfaceSiblingGlobs("use super::*;", "commands"),
  /production imports must be explicit.*use super::\*/,
);
assert.doesNotThrow(() =>
  assertNoProductionRuntimeSurfaceSiblingGlobs(
    "#[cfg(test)]\nmod tests { use super::*; }",
    "commands",
  ),
);

assert.deepEqual(
  unstableSurfaceReferenceLines(
    "// unstable_surface in a comment\nconst NAME: &str = \"unstable_surface\";\nuse crate::unstable_surface::SurfaceCursor;",
  ),
  [3],
);

{
  const relativePath = "crates/orca-runtime/src/runtime_surface/interaction.rs";
  assert.deepEqual(
    validateNoLegacyInteractionSymbols({
      repoRoot,
      sourcePaths: [relativePath],
      sourceOverrides: new Map([
        [relativePath, "pub struct SurfaceInteractionRequest;"],
        ["target/generated.rs", "pub struct RuntimePendingInteractionStore;"],
        [
          "flux/changes/example/tech_spec.rs",
          "pub struct RuntimePendingInteractionRecord;",
        ],
      ]),
    }),
    [],
    "legacy interaction deletion gate only scans the explicit checked-in Rust source scope",
  );
}

for (const [symbol, source] of [
  ["RuntimePendingInteractionStore", "pub struct RuntimePendingInteractionStore;"],
  ["RuntimePendingInteractionRecord", "pub struct RuntimePendingInteractionRecord;"],
  [
    "with_pending_interactions",
    "impl HostedTurnRequest { fn with_pending_interactions(self) -> Self { self } }",
  ],
]) {
  const relativePath = "crates/orca-runtime/src/synthetic_legacy_interaction.rs";
  expectFailure(
    `${symbol} is rejected by the legacy interaction deletion gate`,
    () =>
      validateNoLegacyInteractionSymbols({
        repoRoot,
        sourcePaths: [relativePath],
        sourceOverrides: new Map([[relativePath, source]]),
      }),
    new RegExp(`${relativePath.replaceAll("/", "\\/")}:1: ${symbol}`),
  );
}

for (const excludedPath of [
  "target/generated.rs",
  "flux/changes/example/tech_spec.rs",
  "crates/../flux/changes/example/tech_spec.rs",
  "crates/generated/legacy.rs",
]) {
  expectFailure(
    `${excludedPath} cannot be added to the legacy interaction deletion gate source scope`,
    () =>
      validateNoLegacyInteractionSymbols({
        repoRoot,
        sourcePaths: [excludedPath],
        sourceOverrides: new Map([[excludedPath, "pub struct SurfaceInteractionRequest;"]]),
      }),
    /source must be checked-in Rust under crates\//,
  );
}

function appSourceOverride(extraSource) {
  const relativePath = "crates/orca-tui/src/app.rs";
  const absolutePath = path.join(repoRoot, relativePath);
  return new Map([[relativePath, `${readFileSync(absolutePath, "utf8")}\n${extraSource}\n`]]);
}

function sourceOverride(relativePath, source) {
  return new Map([[relativePath, source]]);
}

expectFailure(
  "TUI owner types cannot be imported from types.rs",
  () =>
    assertNoTuiOwnerTypeImportsFromTypes({
      repoRoot,
      sourceOverrides: sourceOverride(
        "crates/orca-tui/src/app.rs",
        "use crate::types::{AppState, UserAction};",
      ),
    }),
  /TUI owner types must be imported from their owner modules, not crate::types:[\s\S]*UserAction/,
);

expectFailure(
  "TUI owner wildcard imports cannot be imported from types.rs",
  () =>
    assertNoTuiOwnerTypeImportsFromTypes({
      repoRoot,
      sourceOverrides: sourceOverride(
        "crates/orca-tui/src/app.rs",
        "use crate::types::*;",
      ),
    }),
  /TUI owner types must be imported from their owner modules, not crate::types:[\s\S]*wildcard owner import/,
);

expectFailure(
  "TUI owner qualified paths cannot use types.rs",
  () =>
    assertNoTuiOwnerTypeImportsFromTypes({
      repoRoot,
      sourceOverrides: sourceOverride(
        "crates/orca-tui/src/app.rs",
        "fn uses_owner() { let _ = crate::types::ChatMessage::System(String::new()); }",
      ),
    }),
  /TUI owner types must be imported from their owner modules, not crate::types:[\s\S]*crate::types::ChatMessage/,
);

function expectUnlistedRuntimeMutation(label, functionName, body) {
  expectFailure(
    label,
    () =>
      validateCurrentInventories(cloneManifest(), {
        repoRoot,
        sourceOverrides: appSourceOverride(`fn ${functionName}() { ${body} }`),
      }),
    new RegExp(`unlisted mutation-capable TUI entrypoint ${functionName}`),
  );
}

for (const [id, relativePath, anchor, replacement] of [
  [
    "task.registry",
    "crates/orca-runtime/src/tasks.rs",
    /pub\(crate\)\s+fn\s+with_terminal_main_session_reconciliation\s*</,
    "pub(crate) fn removed_terminal_main_session_reconciliation<",
  ],
  [
    "task.reconciliation_commit_authority",
    "crates/orca-runtime/src/runtime_surface/commit.rs",
    /pub\(crate\)\s+fn\s+commit_terminal_task_reconciliation_batch\s*\(/,
    "pub(crate) fn removed_terminal_task_reconciliation_batch(",
  ],
  [
    "task.active_adoption_registry_receipt",
    "crates/orca-runtime/src/tasks.rs",
    /pub\(crate\)\s+fn\s+with_active_main_session_adoption\s*</,
    "pub(crate) fn removed_active_main_session_adoption<",
  ],
  [
    "task.active_adoption_commit_authority",
    "crates/orca-runtime/src/runtime_surface/commit.rs",
    /pub\(crate\)\s+fn\s+commit_active_task_adoption_batch\s*\(/,
    "pub(crate) fn removed_active_task_adoption_batch(",
  ],
]) {
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  assert.match(source, anchor, `${id} production fixture must contain its anchor`);
  expectFailure(
    `${id} production anchor cannot disappear while manifest references remain`,
    () =>
      validateCurrentInventories(cloneManifest(), {
        repoRoot,
        sourceOverrides: sourceOverride(relativePath, source.replace(anchor, replacement)),
      }),
    new RegExp(`${id.replaceAll(".", "\\.")} source does not contain its reviewed production anchor`),
  );
  expectFailure(
    `${id} import test and enum decoys cannot replace the production anchor`,
    () =>
      validateCurrentInventories(cloneManifest(), {
        repoRoot,
        sourceOverrides: sourceOverride(
          relativePath,
          `${source.replace(anchor, replacement)}\nuse crate::${id.replaceAll(".", "_")};\n#[cfg(test)] fn ${id.replaceAll(".", "_")}() {}\nenum ${id.replaceAll(".", "_")}Marker { Present }`,
        ),
      }),
    new RegExp(`${id.replaceAll(".", "\\.")} source does not contain its reviewed production anchor`),
  );
}

for (const relativePath of [
  "crates/orca-runtime/tests/runtime_surface_manifest.rs",
  "crates/orca-tui/src/surface_boundary_tests.rs",
]) {
  assert.doesNotMatch(
    readFileSync(path.join(repoRoot, relativePath), "utf8"),
    /std::process::Command|Command::new\s*\(|repository_(?:manifest_)?validator|validate-runtime-surface-contract\.mjs/,
    `${relativePath} must remain process-independent and leave repository validation to Node tests`,
  );
}

expectFailure(
  "malformed JSON is rejected",
  () => parseManifestText('{"schema_version":'),
  /malformed manifest JSON/,
);

{
  const manifest = cloneManifest();
  manifest.artifact_bundle.private_contract_sha256 = "0".repeat(64);
  expectFailure(
    "artifact hash mismatches are rejected",
    () => validateArtifactBundle(manifest, { repoRoot }),
    /private contract SHA-256 mismatch/,
  );
}

{
  const digest = JSON.parse(readFileSync(digestPath, "utf8"));
  digest.artifacts[0].sha256 = "0".repeat(64);
  expectFailure(
    "reviewed artifact digest mismatches are rejected without commit metadata",
    () => validateArtifactDigest(digest, { repoRoot }),
    /artifact digest SHA-256 mismatch for .*private-contract\.md/,
  );
}

{
  const manifest = cloneManifest();
  manifest.source_facts.push(structuredClone(manifest.source_facts[0]));
  expectFailure(
    "duplicate inventory ids are rejected",
    () => validateCandidate(manifest),
    /source_facts contains duplicate id/,
  );
}

{
  const manifest = cloneManifest();
  manifest.source_facts[0].pop();
  expectFailure(
    "rows must match declared column widths",
    () => validateCandidate(manifest),
    /source_facts row 0 has width/,
  );
}

{
  const manifest = cloneManifest();
  const cancel = manifest.thread_commands.find((row) => row[0] === "CancelOperation");
  cancel[2] = "UnknownCommandTarget";
  expectFailure(
    "command targets must be closed",
    () => validateCandidate(manifest),
    /CancelOperation has unknown target/,
  );
}

{
  const manifest = cloneManifest();
  const resume = manifest.thread_commands.find((row) => row[0] === "ResumeOperation");
  resume[9] = [];
  expectFailure(
    "mutation commands must retain required acknowledgements",
    () => validateCandidate(manifest),
    /ResumeOperation has no required acknowledgements/,
  );
}

{
  const manifest = cloneManifest();
  manifest.task_status_transitions[0][1] = "UnknownStatus";
  expectFailure(
    "transition endpoints must belong to a closed state inventory",
    () => validateCandidate(manifest),
    /task_status_transitions has unknown target state UnknownStatus/,
  );
}

{
  const manifest = cloneManifest();
  manifest.phase_0a_manifest_invariants[0] = "placeholder invariant text";
  expectFailure(
    "the exact reviewed invariant registry is closed",
    () => validateCandidate(manifest),
    /unknown phase_0a_manifest_invariant: placeholder invariant text/,
  );
}

for (const table of ["task_status_transitions", "subagent_status_transitions"]) {
  const manifest = cloneManifest();
  manifest[table].push(["Blocked", "Running"]);
  expectFailure(
    `${table} keeps Blocked absorbing`,
    () => validateCandidate(manifest),
    new RegExp(`${table} allows terminal source Blocked to transition`),
  );
}

{
  const manifest = cloneManifest();
  manifest.operation_terminal_mapping[0][0] = "Completed(Failed)";
  expectFailure(
    "impossible completed-failed terminal sources are rejected",
    () => validateCandidate(manifest),
    /operation terminal mapping contains impossible source Completed\(Failed\)/,
  );
}

{
  const manifest = cloneManifest();
  manifest.closed_inventory.surface_commit_batch_limits.canonical_encoded_byte_limit = 16_777_216;
  expectFailure(
    "the reviewed surface batch byte limit cannot be weakened",
    () => validateCandidate(manifest),
    /surface batch canonical byte limit must be 8388608/,
  );
}

{
  const manifest = cloneManifest();
  manifest.operation_transitions[0][2] = "";
  expectFailure(
    "operation transition triggers are required",
    () => validateCandidate(manifest),
    /operation_transitions row 0 has no trigger/,
  );
}

{
  const manifest = cloneManifest();
  const permissionRoute = manifest.jsonl_routing_matrix.find(
    (row) => row[0] === "permission/respond",
  );
  permissionRoute[1] = "DirectThreadResponder";
  expectFailure(
    "JSONL permission ownership remains on the opaque router",
    () => validateCandidate(manifest),
    /permission\/respond must be owned by OpaquePermissionRouter/,
  );
}

{
  const manifest = cloneManifest();
  manifest.acp_projection_matrix[0][1] = "UnknownAcpDisposition";
  expectFailure(
    "ACP projection dispositions are closed",
    () => validateCandidate(manifest),
    /unknown ACP projection disposition UnknownAcpDisposition/,
  );
}

{
  const manifest = cloneManifest();
  manifest.thread_commands[0][3][0] = "UnknownCapability";
  expectFailure(
    "command capabilities are closed",
    () => validateCandidate(manifest),
    /ReserveOperation has unknown capability UnknownCapability/,
  );
}

{
  const manifest = cloneManifest();
  manifest.thread_commands[0][12][0] = "UnknownCommandError";
  expectFailure(
    "command errors are closed",
    () => validateCandidate(manifest),
    /ReserveOperation has unknown command error UnknownCommandError/,
  );
}

expectReviewedDrift("ACP projection row identities are exact", (manifest) => {
  manifest.acp_projection_matrix[0][0] = "Invented.Fact";
});

expectReviewedDrift("operation edges and triggers are exact", (manifest) => {
  manifest.operation_transitions[0][1] = "Suspended";
  manifest.operation_transitions[0][2] = "Invented.OperationTrigger";
});

expectReviewedDrift("operation terminal dispositions are exact", (manifest) => {
  manifest.operation_terminal_mapping[0][1] = "InventedDisposition";
});

expectReviewedDrift("released JSONL request spellings are exact", (manifest) => {
  manifest.jsonl_request_inventory[0][0] = "invented/request";
});

expectReviewedDrift("released JSONL event spellings are exact", (manifest) => {
  manifest.jsonl_event_inventory[0][0] = "invented_event";
});

expectReviewedDrift("history wire statuses are exact", (manifest) => {
  manifest.history_statuses[0][1] = "invented_status";
});

expectReviewedDrift("operation invariant strings are exact", (manifest) => {
  manifest.operation_generation_invariants[0] = "placeholder";
});

expectReviewedDrift("Goal invariant strings are exact", (manifest) => {
  manifest.goal_generation_identity_contract.invariants[0] = "placeholder";
});

expectReviewedDrift("history invariant strings are exact", (manifest) => {
  manifest.history_contract_invariants[0] = "placeholder";
});

expectReviewedDrift("repair invariant strings are exact", (manifest) => {
  manifest.deferred_state_nonempty_invariants[0] = "placeholder";
});

expectReviewedDrift("command targets cannot authorize themselves", (manifest) => {
  manifest.closed_inventory.command_targets.push("InventedCommandTarget");
  manifest.thread_commands[0][2] = "InventedCommandTarget";
});

expectReviewedDrift("source scopes cannot authorize themselves", (manifest) => {
  manifest.closed_inventory.source_scopes.push("InventedSourceScope");
  manifest.source_facts[0][5] = "InventedSourceScope";
});

expectReviewedDrift("acknowledgement forms cannot authorize themselves", (manifest) => {
  manifest.closed_inventory.acknowledgement_forms.push("InventedAcknowledgement");
  manifest.thread_commands[0][9].push("InventedAcknowledgement");
});

expectReviewedDrift("deferred values cannot authorize themselves", (manifest) => {
  manifest.closed_inventory.deferred_command_values.push("InventedDeferredValue");
  manifest.thread_commands[0][10].push("InventedDeferredValue");
});

expectReviewedDrift("source ACP dispositions cannot authorize themselves", (manifest) => {
  manifest.adapter_dispositions.acp.push("InventedSourceAcpDisposition");
  manifest.source_facts[0][10] = "InventedSourceAcpDisposition";
});

{
  const manifest = cloneManifest();
  manifest.test_vector_generators[0].source = "missing_inventory";
  expectFailure(
    "test generator sources must resolve",
    () => validateCandidate(manifest),
    /test generator legacy_event_inventory references missing source/,
  );
}

{
  const manifest = cloneManifest();
  manifest.source_facts.pop();
  expectFailure(
    "runtime facts must match EventType",
    () => validateCurrentInventories(manifest, { repoRoot }),
    /source_facts does not match current EventType/,
  );
}

{
  const manifest = cloneManifest();
  manifest.closed_inventory.current_tui_user_actions.pop();
  expectFailure(
    "TUI actions must match UserAction",
    () => validateCurrentInventories(manifest, { repoRoot }),
    /current_tui_user_actions does not match current UserAction/,
  );
}

{
  const manifest = cloneManifest();
  const sessionActions = new Set([
    "ForkCurrentSession",
    "RenameCurrentSession",
    "ResumeSavedSession",
    "ForkSavedSession",
    "RenameSavedSession",
    "ArchiveSavedSession",
    "UnarchiveSavedSession",
    "DeleteSavedSession",
  ]);
  manifest.closed_inventory.current_tui_user_actions =
    manifest.closed_inventory.current_tui_user_actions.filter(
      (action) => !sessionActions.has(action),
    );
  expectFailure(
    "inventory drift lists all eight missing current session actions",
    () => validateCurrentInventories(manifest, { repoRoot }),
    /missing: ForkCurrentSession, RenameCurrentSession, ResumeSavedSession, ForkSavedSession, RenameSavedSession, ArchiveSavedSession, UnarchiveSavedSession, DeleteSavedSession/,
  );
}

{
  const manifest = cloneManifest();
  manifest.tui_entrypoints.pop();
  expectFailure(
    "mutation-capable TUI entrypoints are exact",
    () => validateCurrentInventories(manifest, { repoRoot }),
    /tui_entrypoints does not match the baseline inventory/,
  );
}

{
  const relativePath = "crates/orca-tui/src/slash_command_actions.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  const sourceWithCrLf = source.replace(/\r?\n/g, "\r\n");
  const appPath = "crates/orca-tui/src/app.rs";
  const appWithCrLf = readFileSync(path.join(repoRoot, appPath), "utf8").replace(
    /\r?\n/g,
    "\r\n",
  );
  assert.doesNotThrow(
    () =>
      validateCurrentInventories(cloneManifest(), {
        repoRoot,
        sourceOverrides: new Map([
          [relativePath, `// inserted without changing an entrypoint\r\n${sourceWithCrLf}`],
          [appPath, appWithCrLf],
        ]),
      }),
    "entrypoint validation ignores checkout line endings when a reviewed line drifts",
  );
}

{
  // A Windows checkout turns every line ending into CRLF, including the ones
  // that end a comment inside a hashed function.
  const sourceOverrides = new Map();
  const visit = (directory) => {
    for (const entry of readdirSync(directory, { withFileTypes: true })) {
      const absolute = path.join(directory, entry.name);
      if (entry.isDirectory()) visit(absolute);
      else if (entry.isFile() && entry.name.endsWith(".rs")) {
        sourceOverrides.set(
          path.relative(repoRoot, absolute).split(path.sep).join("/"),
          readFileSync(absolute, "utf8").replace(/\r?\n/g, "\r\n"),
        );
      }
    }
  };
  visit(path.join(repoRoot, "crates/orca-tui/src"));
  assert.doesNotThrow(
    () => validateCurrentInventories(cloneManifest(), { repoRoot, sourceOverrides }),
    "reviewed TUI function hashes ignore a CRLF checkout of every TUI source",
  );
}

{
  const manifest = cloneManifest();
  manifest.tui_entrypoints[0][1] = ["README.md:1"];
  expectFailure(
    "TUI entrypoint sources must stay under the TUI source root",
    () => validateCurrentInventories(manifest, { repoRoot }),
    /outside crates\/orca-tui\/src/,
  );
}

{
  const relativePath = "crates/orca-tui/src/hosted_controller.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  const goalActionCalls = source.match(/\bhandle_hosted_goal_action\s*\(/g) ?? [];
  assert.equal(
    goalActionCalls.length,
    6,
    "goal callback mutation fixture must find all six production dispatch calls",
  );
  const withoutGoalActionDispatch = source.replace(
    /\bhandle_hosted_goal_action\s*\(/g,
    "removed_hosted_goal_action_dispatch(",
  );
  assert.match(
    withoutGoalActionDispatch,
    /handle_hosted_goal_action/,
    "goal callback mutation fixture must preserve the import",
  );
  expectFailure(
    "goal callback validation rejects removed production dispatch even when the import remains",
    () =>
      validateCurrentInventories(cloneManifest(), {
        repoRoot,
        sourceOverrides: new Map([[relativePath, withoutGoalActionDispatch]]),
      }),
    /goal_callbacks source does not contain its reviewed entrypoint anchor: crates\/orca-tui\/src\/hosted_controller\.rs/,
  );
}

{
  const relativePath = "crates/orca-tui/src/hosted_goal.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  const withoutGoalActionOwner = source.replace(
    /pub\(crate\)\s+fn\s+handle_hosted_goal_action\s*\(/,
    "pub(crate) fn removed_hosted_goal_action_owner(",
  );
  assert.notEqual(
    withoutGoalActionOwner,
    source,
    "goal owner mutation fixture must remove the production owner definition",
  );
  assert.match(
    withoutGoalActionOwner,
    /\bhandle_hosted_goal_action\s*\(/,
    "goal owner mutation fixture must preserve a call to the removed owner",
  );
  expectFailure(
    "goal callback validation rejects a removed production owner even when calls remain",
    () =>
      validateCurrentInventories(cloneManifest(), {
        repoRoot,
        sourceOverrides: new Map([[relativePath, withoutGoalActionOwner]]),
      }),
    /goal_callbacks source does not contain its reviewed entrypoint anchor: crates\/orca-tui\/src\/hosted_goal\.rs/,
  );
}

{
  const relativePath = "crates/orca-tui/src/hosted_controller.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  const sessionActionCalls = source.match(/\bhandle_hosted_session_action\s*\(/g) ?? [];
  assert.equal(
    sessionActionCalls.length,
    8,
    "session transition mutation fixture must find all eight production dispatch calls",
  );
  const withoutSessionActionDispatch = source.replace(
    /\bhandle_hosted_session_action\s*\(/g,
    "removed_hosted_session_action_dispatch(",
  );
  assert.match(
    withoutSessionActionDispatch,
    /handle_hosted_session_action/,
    "session transition mutation fixture must preserve the import",
  );
  expectFailure(
    "session transition validation rejects removed production dispatch even when the import remains",
    () =>
      validateCurrentInventories(cloneManifest(), {
        repoRoot,
        sourceOverrides: new Map([[relativePath, withoutSessionActionDispatch]]),
      }),
    /session_picker_transition source does not contain its reviewed entrypoint anchor: crates\/orca-tui\/src\/hosted_controller\.rs/,
  );
}

{
  const relativePath = "crates/orca-tui/src/hosted_session_lifecycle.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  const withoutSessionActionOwner = source.replace(
    /pub\(crate\)\s+fn\s+handle_hosted_session_action\s*\(/,
    "pub(crate) fn removed_hosted_session_action_owner(",
  );
  assert.notEqual(
    withoutSessionActionOwner,
    source,
    "session owner mutation fixture must remove the production owner definition",
  );
  assert.match(
    withoutSessionActionOwner,
    /\bhandle_hosted_session_action\s*\(/,
    "session owner mutation fixture must preserve a call to the removed owner",
  );
  expectFailure(
    "session transition validation rejects a removed production owner even when calls remain",
    () =>
      validateCurrentInventories(cloneManifest(), {
        repoRoot,
        sourceOverrides: new Map([[relativePath, withoutSessionActionOwner]]),
      }),
    /session_picker_transition source does not contain its reviewed entrypoint anchor: crates\/orca-tui\/src\/hosted_session_lifecycle\.rs/,
  );
}

{
  const relativePath = "crates/orca-tui/src/app.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  const productionCaller =
    /TuiAgentRuntime::spawn_hosted\(\s*action_rx,\s*event_tx\.clone\(\),\s*MAX_SUPERVISED_TUI_TASKS,\s*agent_controller,\s*move \|agent_controller, command_rx, host\| \{\s*hosted_tui_controller_loop\s*\(/;
  const withoutProductionCaller = source.replace(productionCaller, (matched) =>
    matched.replace("hosted_tui_controller_loop(", "removed_hosted_tui_controller_loop("),
  );
  assert.notEqual(
    withoutProductionCaller,
    source,
    "controller caller fixture must remove the production controller call",
  );
  assert.match(
    withoutProductionCaller,
    /\bhosted_tui_controller_loop\s*\(/,
    "controller caller fixture must preserve test-harness calls",
  );
  expectFailure(
    "session transition validation rejects a removed production controller caller while tests remain",
    () =>
      validateCurrentInventories(cloneManifest(), {
        repoRoot,
        sourceOverrides: new Map([[relativePath, withoutProductionCaller]]),
      }),
    /session_picker_transition source does not contain its reviewed entrypoint anchor: crates\/orca-tui\/src\/app\.rs/,
  );
}

{
  const relativePath = "crates/orca-tui/src/hosted_controller.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  for (const [actionId, pattern, replacement] of [
    [
      "StartSideConversation",
      /\bHostedSideAction::Start\s*\{\s*prompt\s*\}/,
      "HostedSideAction::RemovedStart { prompt }",
    ],
    ["ToggleSideConversation", /\bHostedSideAction::Toggle\b/, "HostedSideAction::RemovedToggle"],
    ["CloseSideConversation", /\bHostedSideAction::Close\b/, "HostedSideAction::RemovedClose"],
  ]) {
    const withoutDispatch = source.replace(pattern, replacement);
    assert.notEqual(
      withoutDispatch,
      source,
      `${actionId} mutation fixture must remove its production dispatch`,
    );
    assert.match(
      withoutDispatch,
      /handle_hosted_side_action/,
      `${actionId} mutation fixture must preserve the owner import`,
    );
    expectFailure(
      `${actionId} validation rejects removed production dispatch while the import remains`,
      () =>
        validateCurrentInventories(cloneManifest(), {
          repoRoot,
          sourceOverrides: new Map([[relativePath, withoutDispatch]]),
        }),
      new RegExp(
        `${actionId} source does not contain its reviewed action anchor: crates\\/orca-tui\\/src\\/hosted_controller\\.rs`,
      ),
    );
  }
}

{
  const relativePath = "crates/orca-tui/src/hosted_side.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  for (const [actionId, variant, pattern, replacement] of [
    [
      "StartSideConversation",
      "Start",
      /\bHostedSideAction::Start\s*\{\s*prompt\s*\}\s*=>/,
      "HostedSideAction::RemovedStart { prompt } =>",
    ],
    [
      "ToggleSideConversation",
      "Toggle",
      /\bHostedSideAction::Toggle\s*=>/,
      "HostedSideAction::RemovedToggle =>",
    ],
    [
      "CloseSideConversation",
      "Close",
      /\bHostedSideAction::Close\s*=>/,
      "HostedSideAction::RemovedClose =>",
    ],
  ]) {
    const withoutOwnerBranch = source.replace(pattern, replacement);
    assert.notEqual(
      withoutOwnerBranch,
      source,
      `${actionId} mutation fixture must remove its production owner branch`,
    );
    assert.match(
      withoutOwnerBranch,
      new RegExp(`\\b${variant}\\b`),
      `${actionId} mutation fixture must preserve its enum or test reference`,
    );
    expectFailure(
      `${actionId} validation rejects removed production owner while other references remain`,
      () =>
        validateCurrentInventories(cloneManifest(), {
          repoRoot,
          sourceOverrides: new Map([[relativePath, withoutOwnerBranch]]),
        }),
      new RegExp(
        `${actionId} source does not contain its reviewed action anchor: crates\\/orca-tui\\/src\\/hosted_side\\.rs`,
      ),
    );
  }
}

{
  const relativePath = "crates/orca-tui/src/hosted_controller.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  for (const [actionId, pattern, replacement] of [
    [
      "Remember",
      /\bHostedContextAction::Remember\s*\{\s*scope\s*,\s*note\s*\}/,
      "HostedContextAction::RemovedRemember { scope, note }",
    ],
    ["Compact", /\bHostedContextAction::Compact\b/, "HostedContextAction::RemovedCompact"],
    ["Backtrack", /\bHostedContextAction::Backtrack\b/, "HostedContextAction::RemovedBacktrack"],
  ]) {
    const withoutDispatch = source.replace(pattern, replacement);
    assert.notEqual(
      withoutDispatch,
      source,
      `${actionId} mutation fixture must remove its production dispatch`,
    );
    assert.match(
      withoutDispatch,
      /handle_hosted_context_action/,
      `${actionId} mutation fixture must preserve the owner import`,
    );
    expectFailure(
      `${actionId} validation rejects removed production dispatch while the import remains`,
      () =>
        validateCurrentInventories(cloneManifest(), {
          repoRoot,
          sourceOverrides: new Map([[relativePath, withoutDispatch]]),
        }),
      new RegExp(
        `${actionId} source does not contain its reviewed action anchor: crates\\/orca-tui\\/src\\/hosted_controller\\.rs`,
      ),
    );
  }
}

{
  const relativePath = "crates/orca-tui/src/hosted_context.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  for (const [actionId, variant, pattern, replacement] of [
    [
      "Remember",
      "Remember",
      /\bHostedContextAction::Remember\s*\{\s*scope\s*,\s*note\s*\}\s*=>/,
      "HostedContextAction::RemovedRemember { scope, note } =>",
    ],
    [
      "Compact",
      "Compact",
      /\bHostedContextAction::Compact\s*=>/,
      "HostedContextAction::RemovedCompact =>",
    ],
    [
      "Backtrack",
      "Backtrack",
      /\bHostedContextAction::Backtrack\s*=>/,
      "HostedContextAction::RemovedBacktrack =>",
    ],
  ]) {
    const withoutOwnerBranch = source.replace(pattern, replacement);
    assert.notEqual(
      withoutOwnerBranch,
      source,
      `${actionId} mutation fixture must remove its production owner branch`,
    );
    assert.match(
      withoutOwnerBranch,
      new RegExp(`\\b${variant}\\b`),
      `${actionId} mutation fixture must preserve its enum or test reference`,
    );
    expectFailure(
      `${actionId} validation rejects removed production owner while other references remain`,
      () =>
        validateCurrentInventories(cloneManifest(), {
          repoRoot,
          sourceOverrides: new Map([[relativePath, withoutOwnerBranch]]),
        }),
      new RegExp(
        `${actionId} source does not contain its reviewed action anchor: crates\\/orca-tui\\/src\\/hosted_context\\.rs`,
      ),
    );
  }
}

{
  const relativePath = "crates/orca-tui/src/hosted_controller.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  const withoutDispatch = source.replace(
    /\bHostedWorkflowAction::Run\s*\{\s*name\s*,\s*args\s*\}/,
    "HostedWorkflowAction::RemovedRun { name, args }",
  );
  assert.notEqual(withoutDispatch, source, "RunWorkflow fixture must remove its production dispatch");
  assert.match(
    withoutDispatch,
    /handle_hosted_workflow_action/,
    "RunWorkflow fixture must preserve the owner import",
  );
  expectFailure(
    "RunWorkflow validation rejects removed production dispatch while the import remains",
    () =>
      validateCurrentInventories(cloneManifest(), {
        repoRoot,
        sourceOverrides: new Map([[relativePath, withoutDispatch]]),
      }),
    /RunWorkflow source does not contain its reviewed action anchor: crates\/orca-tui\/src\/hosted_controller\.rs/,
  );
}

{
  const relativePath = "crates/orca-tui/src/hosted_workflow.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  const withoutOwnerBranch = source.replace(
    /\bHostedWorkflowAction::Run\s*\{\s*name\s*,\s*args\s*\}\s*=>/,
    "HostedWorkflowAction::RemovedRun { name, args } =>",
  );
  assert.notEqual(
    withoutOwnerBranch,
    source,
    "RunWorkflow fixture must remove its production owner branch",
  );
  assert.match(
    withoutOwnerBranch,
    /\bRun\b/,
    "RunWorkflow fixture must preserve an enum or test reference",
  );
  expectFailure(
    "RunWorkflow validation rejects removed production owner while other references remain",
    () =>
      validateCurrentInventories(cloneManifest(), {
        repoRoot,
        sourceOverrides: new Map([[relativePath, withoutOwnerBranch]]),
      }),
    /RunWorkflow source does not contain its reviewed action anchor: crates\/orca-tui\/src\/hosted_workflow\.rs/,
  );
}

{
  const relativePath = "crates/orca-tui/src/hosted_controller.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  for (const [actionId, pattern, replacement] of [
    [
      "ResumeOperation",
      /\bHostedOperationAction::Resume\s*\{\s*operation_id\s*\}/,
      "HostedOperationAction::RemovedResume { operation_id }",
    ],
    [
      "CancelOperation",
      /\bHostedOperationAction::Cancel\s*\{\s*operation_id\s*\}/,
      "HostedOperationAction::RemovedCancel { operation_id }",
    ],
  ]) {
    const withoutDispatch = source.replace(pattern, replacement);
    assert.notEqual(
      withoutDispatch,
      source,
      `${actionId} fixture must remove its production dispatch`,
    );
    assert.match(
      withoutDispatch,
      /handle_hosted_operation_action/,
      `${actionId} fixture must preserve the owner import`,
    );
    expectFailure(
      `${actionId} validation rejects removed production dispatch while the import remains`,
      () =>
        validateCurrentInventories(cloneManifest(), {
          repoRoot,
          sourceOverrides: new Map([[relativePath, withoutDispatch]]),
        }),
      new RegExp(
        `${actionId} source does not contain its reviewed action anchor: crates\\/orca-tui\\/src\\/hosted_controller\\.rs`,
      ),
    );
  }
}

{
  const relativePath = "crates/orca-tui/src/hosted_operation.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  for (const [actionId, variant, pattern, replacement] of [
    [
      "ResumeOperation",
      "Resume",
      /\bHostedOperationAction::Resume\s*\{\s*operation_id\s*\}\s*=>/,
      "HostedOperationAction::RemovedResume { operation_id } =>",
    ],
    [
      "CancelOperation",
      "Cancel",
      /\bHostedOperationAction::Cancel\s*\{\s*operation_id\s*\}\s*=>/,
      "HostedOperationAction::RemovedCancel { operation_id } =>",
    ],
  ]) {
    const withoutOwnerBranch = source.replace(pattern, replacement);
    assert.notEqual(
      withoutOwnerBranch,
      source,
      `${actionId} fixture must remove its production owner branch`,
    );
    assert.match(
      withoutOwnerBranch,
      new RegExp(`HostedOperationAction::${variant}`),
      `${actionId} fixture must preserve its enum or test reference`,
    );
    expectFailure(
      `${actionId} validation rejects removed production owner while other references remain`,
      () =>
        validateCurrentInventories(cloneManifest(), {
          repoRoot,
          sourceOverrides: new Map([[relativePath, withoutOwnerBranch]]),
        }),
      new RegExp(
        `${actionId} source does not contain its reviewed action anchor: crates\\/orca-tui\\/src\\/hosted_operation\\.rs`,
      ),
    );
  }
}

{
  const relativePath = "crates/orca-tui/src/hosted_controller.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  const withoutDispatch = source.replace(
    /\bHostedPlanAction::ImplementApproved\s*\{\s*prompt\s*,\s*approval_mode\s*,?\s*\}/,
    "HostedPlanAction::RemovedImplementApproved { prompt, approval_mode }",
  );
  assert.notEqual(
    withoutDispatch,
    source,
    "ImplementApprovedPlan fixture must remove its production dispatch",
  );
  assert.match(
    withoutDispatch,
    /handle_hosted_plan_action/,
    "ImplementApprovedPlan fixture must preserve the owner import",
  );
  expectFailure(
    "ImplementApprovedPlan validation rejects removed dispatch while the import remains",
    () =>
      validateCurrentInventories(cloneManifest(), {
        repoRoot,
        sourceOverrides: new Map([[relativePath, withoutDispatch]]),
      }),
    /ImplementApprovedPlan source does not contain its reviewed action anchor: crates\/orca-tui\/src\/hosted_controller\.rs/,
  );
}

{
  const relativePath = "crates/orca-tui/src/hosted_plan.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  const withoutOwnerBranch = source.replace(
    /\bHostedPlanAction::ImplementApproved\s*\{\s*prompt\s*,\s*approval_mode\s*,?\s*\}\s*=>/,
    "HostedPlanAction::RemovedImplementApproved { prompt, approval_mode } =>",
  );
  assert.notEqual(
    withoutOwnerBranch,
    source,
    "ImplementApprovedPlan fixture must remove its production owner branch",
  );
  assert.match(
    withoutOwnerBranch,
    /HostedPlanAction::ImplementApproved/,
    "ImplementApprovedPlan fixture must preserve its enum or test reference",
  );
  expectFailure(
    "ImplementApprovedPlan validation rejects removed owner while other references remain",
    () =>
      validateCurrentInventories(cloneManifest(), {
        repoRoot,
        sourceOverrides: new Map([[relativePath, withoutOwnerBranch]]),
      }),
    /ImplementApprovedPlan source does not contain its reviewed action anchor: crates\/orca-tui\/src\/hosted_plan\.rs/,
  );
}

{
  const relativePath = "crates/orca-tui/src/hosted_controller.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  for (const [actionId, pattern, replacement] of [
    [
      "ResolveBackgroundApproval",
      /\bHostedTaskAction::ResolveBackgroundApproval\s*\{\s*id\s*,\s*approved\s*,?\s*\}/,
      "HostedTaskAction::RemovedResolveBackgroundApproval { id, approved }",
    ],
    [
      "StopTask",
      /\bHostedTaskAction::Stop\s*\{\s*task_id\s*\}/,
      "HostedTaskAction::RemovedStop { task_id }",
    ],
    [
      "ForegroundTask",
      /\bHostedTaskAction::Foreground\s*\{\s*task_id\s*\}/,
      "HostedTaskAction::RemovedForeground { task_id }",
    ],
  ]) {
    const withoutDispatch = source.replace(pattern, replacement);
    assert.notEqual(
      withoutDispatch,
      source,
      `${actionId} fixture must remove its production dispatch`,
    );
    assert.match(
      withoutDispatch,
      /handle_hosted_task_action/,
      `${actionId} fixture must preserve the owner import`,
    );
    expectFailure(
      `${actionId} validation rejects removed production dispatch while the import remains`,
      () =>
        validateCurrentInventories(cloneManifest(), {
          repoRoot,
          sourceOverrides: new Map([[relativePath, withoutDispatch]]),
        }),
      new RegExp(
        `${actionId} source does not contain its reviewed action anchor: crates\\/orca-tui\\/src\\/hosted_controller\\.rs`,
      ),
    );
  }
}

{
  const relativePath = "crates/orca-tui/src/background_tasks.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  for (const [actionId, variant, pattern, replacement] of [
    [
      "ResolveBackgroundApproval",
      "ResolveBackgroundApproval",
      /\bHostedTaskAction::ResolveBackgroundApproval\s*\{\s*id\s*,\s*approved\s*,?\s*\}\s*=>/,
      "HostedTaskAction::RemovedResolveBackgroundApproval { id, approved } =>",
    ],
    [
      "StopTask",
      "Stop",
      /\bHostedTaskAction::Stop\s*\{\s*task_id\s*\}\s*=>/,
      "HostedTaskAction::RemovedStop { task_id } =>",
    ],
    [
      "ForegroundTask",
      "Foreground",
      /\bHostedTaskAction::Foreground\s*\{\s*task_id\s*\}\s*=>/,
      "HostedTaskAction::RemovedForeground { task_id } =>",
    ],
  ]) {
    const withoutOwnerBranch = source.replace(pattern, replacement);
    assert.notEqual(
      withoutOwnerBranch,
      source,
      `${actionId} fixture must remove its production owner branch`,
    );
    assert.match(
      withoutOwnerBranch,
      new RegExp(`HostedTaskAction::${variant}`),
      `${actionId} fixture must preserve its enum or test reference`,
    );
    expectFailure(
      `${actionId} validation rejects removed production owner while other references remain`,
      () =>
        validateCurrentInventories(cloneManifest(), {
          repoRoot,
          sourceOverrides: new Map([[relativePath, withoutOwnerBranch]]),
        }),
      new RegExp(
        `${actionId} source does not contain its reviewed action anchor: crates\\/orca-tui\\/src\\/background_tasks\\.rs`,
      ),
    );
  }
}

{
  const relativePath = "crates/orca-tui/src/idle_submit_actions.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  const pattern =
    /\blet\s+_\s*=\s*action_tx\.send\(UserAction::RespondToInteraction\s*\{\s*key\s*,\s*response\s*\}\);/;
  const withoutPendingInputDispatch = source.replace(
    pattern,
    "let _ = action_tx.send(UserAction::RemovedRespondToInteraction { key, response });",
  );
  assert.notEqual(
    withoutPendingInputDispatch,
    source,
    "RespondToInteraction fixture must remove its pending-input production dispatch",
  );
  assert.match(
    withoutPendingInputDispatch,
    /RespondToInteraction/,
    "RespondToInteraction fixture must preserve its tests and other references",
  );
  expectFailure(
    "RespondToInteraction validation rejects removed pending-input dispatch while tests remain",
    () =>
      validateCurrentInventories(cloneManifest(), {
        repoRoot,
        sourceOverrides: new Map([[relativePath, withoutPendingInputDispatch]]),
      }),
    /RespondToInteraction source does not contain its reviewed action anchor: crates\/orca-tui\/src\/idle_submit_actions\.rs/,
  );
}

{
  const relativePath = "crates/orca-tui/src/action_dispatcher.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  const pattern =
    /\bUserAction::RespondToInteraction\s*\{\s*key\s*,\s*response\s*\}\s*=>/;
  const withoutPrioritizedOwner = source.replace(
    pattern,
    "UserAction::RemovedRespondToInteraction { key, response } =>",
  );
  assert.notEqual(
    withoutPrioritizedOwner,
    source,
    "RespondToInteraction fixture must remove its prioritized owner branch",
  );
  assert.match(
    withoutPrioritizedOwner,
    /RespondToInteraction/,
    "RespondToInteraction fixture must preserve its tests and other references",
  );
  expectFailure(
    "RespondToInteraction validation rejects removed prioritized owner while tests remain",
    () =>
      validateCurrentInventories(cloneManifest(), {
        repoRoot,
        sourceOverrides: new Map([[relativePath, withoutPrioritizedOwner]]),
      }),
    /RespondToInteraction source does not contain its reviewed action anchor: crates\/orca-tui\/src\/action_dispatcher\.rs/,
  );
}

{
  const relativePath = "crates/orca-tui/src/renderer_interaction_acks.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  const pattern = /use\s+crate::runtime_event_actions::handle_interaction_response_ack;/;
  const withoutInteractionAckDrain = source.replace(
    pattern,
    "use crate::runtime_event_actions::removed_interaction_response_ack;",
  );
  assert.notEqual(
    withoutInteractionAckDrain,
    source,
    "RespondToInteraction fixture must remove its production acknowledgement drain",
  );
  assert.match(
    withoutInteractionAckDrain,
    /handle_interaction_response_ack\(acknowledgement,\s*state,\s*textarea,\s*vim_state,\s*theme\);/,
    "RespondToInteraction fixture must preserve its masking production reducer call",
  );
  expectFailure(
    "RespondToInteraction validation rejects removed acknowledgement drain while tests remain",
    () =>
      validateCurrentInventories(cloneManifest(), {
        repoRoot,
        sourceOverrides: new Map([[relativePath, withoutInteractionAckDrain]]),
      }),
    /RespondToInteraction source does not contain its reviewed action anchor: crates\/orca-tui\/src\/renderer_interaction_acks\.rs/,
  );
}

{
  const manifest = cloneManifest();
  const appPath = path.join(repoRoot, "crates/orca-tui/src/app.rs");
  const syntheticApp = `${readFileSync(appPath, "utf8")}\n\
fn synthetic_surface_mutation(runtime_thread: &RuntimeThreadHandle) {\n\
    let _ = runtime_thread.mutate(RuntimeThreadMutation::SetModel(None));\n\
}\n`;
  expectFailure(
    "unlisted mutation-capable TUI call sites are rejected",
    () =>
      validateCurrentInventories(manifest, {
        repoRoot,
        sourceOverrides: new Map([["crates/orca-tui/src/app.rs", syntheticApp]]),
      }),
    /unlisted mutation-capable TUI entrypoint synthetic_surface_mutation/,
  );
}

for (const [label, functionName, body] of [
  [
    "UFCS RuntimeThreadHandle::mutate is detected",
    "synthetic_ufcs_mutate",
    "RuntimeThreadHandle::mutate(runtime_thread, RuntimeThreadMutation::SetModel(None));",
  ],
  ["RuntimeThreadHandle::start_turn is detected", "synthetic_start_turn", "thread.start_turn(request, sink);"],
  [
    "RuntimeThreadHandle::start_turn_with_config is detected",
    "synthetic_start_turn_with_config",
    "thread.start_turn_with_config(request, sink, config);",
  ],
  ["runtime thread shutdown is detected", "synthetic_thread_shutdown", "runtime_thread.shutdown();"],
  ["RuntimeHost::shutdown UFCS is detected", "synthetic_host_shutdown", "RuntimeHost::shutdown(host);"],
  ["workflow launch is detected", "synthetic_launch_workflow", "runtime_thread.launch_workflow(request);"],
  [
    "backtrack mutation is detected",
    "synthetic_backtrack",
    "RuntimeThreadHandle::backtrack_last_user(runtime_thread);",
  ],
  ["host thread creation is detected", "synthetic_start_thread", "host.start_thread_with_request(request);"],
]) {
  expectUnlistedRuntimeMutation(label, functionName, body);
}

for (const [label, source] of [
  [
    "type aliases cannot evade associated shutdown detection",
    `type RuntimeAlias = RuntimeThreadHandle;
fn synthetic_type_alias_shutdown() { RuntimeAlias::shutdown(runtime_thread); }`,
  ],
  [
    "import aliases cannot evade associated shutdown detection",
    `use orca_runtime::RuntimeThreadHandle as RuntimeAlias;
fn synthetic_import_alias_shutdown() { RuntimeAlias::shutdown(runtime_thread); }`,
  ],
  [
    "associated function items cannot evade shutdown detection",
    `fn synthetic_function_item_shutdown() { let stop = RuntimeThreadHandle::shutdown; stop(runtime_thread); }`,
  ],
  [
    "qualified associated function items cannot evade shutdown detection",
    `fn synthetic_qualified_function_item_shutdown() { let stop = <RuntimeThreadHandle>::shutdown; stop(runtime_thread); }`,
  ],
  [
    "trait-qualified associated function items cannot evade shutdown detection",
    `fn synthetic_trait_qualified_function_item_shutdown() { let stop = <RuntimeThreadHandle as RuntimeThreadOps>::shutdown; stop(runtime_thread); }`,
  ],
  [
    "multiline associated function paths cannot evade shutdown detection",
    `fn synthetic_multiline_associated_shutdown() {
  <orca_runtime::
    RuntimeThreadHandle>::
    shutdown(runtime_thread);
}`,
  ],
]) {
  expectFailure(
    label,
    () =>
      validateCurrentInventories(cloneManifest(), {
        repoRoot,
        sourceOverrides: appSourceOverride(source),
      }),
    /unlisted mutation-capable TUI entrypoint synthetic_/,
  );
}

for (const [label, source] of [
  [
    "same-line import aliases cannot suppress associated scanning",
    `use orca_runtime::RuntimeThreadHandle as RuntimeAlias; fn synthetic_same_line_alias() { RuntimeAlias::shutdown(runtime_thread); }`,
  ],
  [
    "same-line imports cannot suppress direct associated items",
    `use std::sync::Arc; fn synthetic_same_line_direct() { let stop = RuntimeThreadHandle::shutdown; stop(runtime_thread); }`,
  ],
  [
    "multiline use groups mask only the declaration span",
    `use std::{
  collections::HashMap,
  sync::Arc,
}; fn synthetic_multiline_use_group() { let stop = RuntimeThreadHandle::shutdown; stop(runtime_thread); }`,
  ],
  [
    "masked comments and strings do not extend use declaration spans",
    `use std::sync::Arc; /* use bogus::RuntimeThreadHandle; */ fn synthetic_use_comment_edge() { let text = "use bogus::RuntimeThreadHandle;"; let stop = RuntimeThreadHandle::shutdown; stop(runtime_thread); }`,
  ],
]) {
  expectFailure(
    label,
    () =>
      validateCurrentInventories(cloneManifest(), {
        repoRoot,
        sourceOverrides: appSourceOverride(source),
      }),
    /unlisted mutation-capable TUI entrypoint synthetic_/,
  );
}

expectFailure(
  "raw use identifiers cannot be mistaken for use declarations",
  () =>
    validateCurrentInventories(cloneManifest(), {
      repoRoot,
      sourceOverrides: appSourceOverride(
        `fn probe_raw_use() { let r#use = RuntimeThreadHandle::shutdown; r#use(runtime_thread); }`,
      ),
    }),
  /unlisted mutation-capable TUI entrypoint probe_raw_use/,
);

for (const [label, source] of [
  [
    "comments and whitespace before true use items preserve later tokens",
    `pub /* visibility comment */ use std::sync::Arc; fn synthetic_commented_true_use() { let stop = RuntimeThreadHandle::shutdown; stop(runtime_thread); }`,
  ],
  [
    "other raw identifiers remain visible to associated scanning",
    `fn synthetic_other_raw_identifier() { let r#user = RuntimeThreadHandle::shutdown; r#user(runtime_thread); }`,
  ],
]) {
  expectFailure(
    label,
    () =>
      validateCurrentInventories(cloneManifest(), {
        repoRoot,
        sourceOverrides: appSourceOverride(source),
      }),
    /unlisted mutation-capable TUI entrypoint synthetic_/,
  );
}

for (const [label, functionName, item] of [
  ["policy function items cannot evade detection", "synthetic_policy_function_item", "folder_trust::set_trust"],
  ["memory function items cannot evade detection", "synthetic_memory_function_item", "orca_runtime::memory::remember_user"],
  ["credential function items cannot evade detection", "synthetic_credential_function_item", "crate::save_api_key"],
  ["Goal helper function items cannot evade detection", "synthetic_goal_helper_function_item", "crate::update_goal_status_for_session"],
  ["catalog function items cannot evade detection", "synthetic_catalog_function_item", "orca_mcp::initialize_registry"],
  ["MCP reconnect function items cannot evade detection", "synthetic_mcp_reconnect_function_item", "orca_mcp::McpRegistry::reconnect_server"],
  ["MCP prompt function items cannot evade detection", "synthetic_mcp_prompt_function_item", "McpRegistry::get_prompt"],
]) {
  expectUnlistedRuntimeMutation(label, functionName, `let authority = ${item};`);
}

expectFailure(
  "unknown generic associated function items fail closed",
  () =>
    validateCurrentInventories(cloneManifest(), {
      repoRoot,
      sourceOverrides: appSourceOverride(
        `fn synthetic_unknown_generic_associated_shutdown<T>(value: T) { let stop = T::shutdown; stop(value); }`,
      ),
    }),
  /unclassified associated TUI function item synthetic_unknown_generic_associated_shutdown/,
);

for (const [label, source] of [
  [
    "free authority function import aliases retain authority",
    `use folder_trust::set_trust as update_trust;
fn synthetic_authority_function_import_alias() { update_trust(&cwd, TrustLevel::Trusted); }`,
  ],
  [
    "qualified UserAction paths retain routing authority",
    `fn synthetic_qualified_user_action() { action_tx.send(crate::protocol::UserAction::Cancel); }`,
  ],
  [
    "UserAction parameters retain routing authority",
    `fn synthetic_user_action_parameter(action_tx: Sender<UserAction>, action: UserAction) { action_tx.send(action); }`,
  ],
  [
    "UserAction type import aliases retain routing authority",
    `use crate::protocol::UserAction as Action;
fn synthetic_user_action_type_alias() { action_tx.send(Action::Cancel); }`,
  ],
  [
    "UserAction variant import aliases retain routing authority",
    `use crate::protocol::UserAction::Cancel as Stop;
fn synthetic_user_action_variant_alias() { action_tx.send(Stop); }`,
  ],
  [
    "UserAction typed locals retain routing authority",
    `fn synthetic_user_action_typed_local() { let action: UserAction = UserAction::Cancel; action_tx.send(action); }`,
  ],
  [
    "UserAction assignment retains routing authority",
    `fn synthetic_user_action_assignment() { let mut action; action = UserAction::Cancel; action_tx.send(action); }`,
  ],
  [
    "UserAction alias chains retain routing authority",
    `fn synthetic_user_action_alias_chain() { let first = UserAction::Cancel; let action = first; action_tx.send(action); }`,
  ],
  [
    "imported authority function items retain authority through rebinding",
    `use folder_trust::set_trust as update_trust;
fn synthetic_authority_function_rebinding() { let apply = update_trust; apply(&cwd, TrustLevel::Trusted); }`,
  ],
]) {
  expectFailure(
    label,
    () =>
      validateCurrentInventories(cloneManifest(), {
        repoRoot,
        sourceOverrides: appSourceOverride(source),
      }),
    /unlisted mutation-capable TUI entrypoint synthetic_/,
  );
}

expectFailure(
  "unresolved values sent through an action sender fail closed",
  () =>
    validateCurrentInventories(cloneManifest(), {
      repoRoot,
      sourceOverrides: appSourceOverride(
        `fn synthetic_unresolved_user_action_send() { action_tx.send(possibly_action); }`,
      ),
    }),
  /unresolved possible UserAction send synthetic_unresolved_user_action_send/,
);

{
  const relativePath = "crates/orca-tui/src/renderer_event_router.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  const withoutOwnerCall = source.replace(
    /\bself\.runtime\.handle\s*\(/,
    "self.removed_runtime.handle(",
  );
  assert.notEqual(
    withoutOwnerCall,
    source,
    "renderer runtime fixture must remove the production event-router delegation",
  );
  assert.match(
    withoutOwnerCall,
    /use\s+crate::renderer_runtime::RendererRuntimeEventOwner;/,
    "renderer runtime fixture must preserve the owner import",
  );
  expectFailure(
    "renderer runtime validation rejects a removed event-router delegation while the owner import remains",
    () =>
      validateCurrentInventories(cloneManifest(), {
        repoRoot,
        sourceOverrides: sourceOverride(relativePath, withoutOwnerCall),
      }),
    /renderer_runtime_events source does not contain its reviewed entrypoint anchor: crates\/orca-tui\/src\/renderer_event_router\.rs/,
  );
}

{
  const relativePath = "crates/orca-tui/src/renderer_runtime.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  for (const [label, pattern, replacement, preserved] of [
    [
      "attachment admission",
      /match\s+accept_attached_tui_event\s*\(/,
      "match removed_accept_attached_tui_event(",
      /use crate::attachment_routing::accept_attached_tui_event/,
    ],
    [
      "deferred prompt consumption",
      /self\.pending_initial_prompt\.take\(\)/,
      "self.pending_initial_prompt.removed_take()",
      /pending_initial_prompt/,
    ],
    [
      "general reducer delegation",
      /tui_event\s*=>\s*\{\s*handle_runtime_event\s*\(/,
      "tui_event => { removed_handle_runtime_event(",
      /use crate::runtime_event_actions::handle_runtime_event/,
    ],
  ]) {
    const withoutProductionPath = source.replace(pattern, replacement);
    assert.notEqual(
      withoutProductionPath,
      source,
      `${label} fixture must remove its production path`,
    );
    assert.match(
      withoutProductionPath,
      preserved,
      `${label} fixture must preserve a masking import, field, or test reference`,
    );
    expectFailure(
      `renderer runtime validation rejects removed ${label} while other references remain`,
      () =>
        validateCurrentInventories(cloneManifest(), {
          repoRoot,
          sourceOverrides: sourceOverride(relativePath, withoutProductionPath),
        }),
      /renderer_runtime_events source does not contain its reviewed entrypoint anchor: crates\/orca-tui\/src\/renderer_runtime\.rs/,
    );
  }
}

{
  const relativePath = "crates/orca-tui/src/app.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  for (const [label, pattern, replacement, preserved] of [
    [
      "owner construction",
      /RendererRuntimeInboxOwner::new\(pending_event_rx\)/,
      "RemovedRuntimeInboxOwner::new(pending_event_rx)",
      /use\s+crate::renderer_runtime_inbox::RendererRuntimeInboxOwner;/,
    ],
    [
      "mention-inbox-agent shutdown order",
      /finish_tui_run\(\s*renderer_result,\s*\|\|\s*renderer_runtime\.shutdown\(\),\s*\|\|\s*renderer_runtime_inbox\.shutdown\(\),\s*\|\|\s*agent_runtime\.shutdown\(\),\s*\)\?;/,
      "finish_tui_run(renderer_result, || renderer_runtime_inbox.shutdown(), || renderer_runtime.shutdown(), || agent_runtime.shutdown())?;",
      /RendererRuntimeInboxOwner::new\(pending_event_rx\)/,
    ],
  ]) {
    const withoutProductionPath = source.replace(pattern, replacement);
    assert.notEqual(
      withoutProductionPath,
      source,
      `${label} fixture must remove its production app path`,
    );
    assert.match(
      withoutProductionPath,
      preserved,
      `${label} fixture must preserve a masking import, construction, or shutdown call`,
    );
    expectFailure(
      `renderer runtime inbox validation rejects removed ${label} while masking references remain`,
      () =>
        validateCurrentInventories(cloneManifest(), {
          repoRoot,
          sourceOverrides: sourceOverride(relativePath, withoutProductionPath),
        }),
      /renderer_runtime_inbox source does not contain its reviewed entrypoint anchor: crates\/orca-tui\/src\/app\.rs/,
    );
  }
}

{
  const relativePath = "crates/orca-tui/src/renderer_loop.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  const withoutPendingDelegation = source.replace(
    /runtime_inbox\.pending\(\)/,
    "runtime_inbox.removed_pending()",
  );
  assert.notEqual(
    withoutPendingDelegation,
    source,
    "renderer runtime inbox fixture must remove loop pending delegation",
  );
  assert.match(
    withoutPendingDelegation,
    /RendererRuntimeInboxOwner/,
    "renderer runtime inbox fixture must preserve the masking owner field and import",
  );
  expectFailure(
    "renderer runtime inbox validation rejects removed loop delegation while owner references remain",
    () =>
      validateCurrentInventories(cloneManifest(), {
        repoRoot,
        sourceOverrides: sourceOverride(relativePath, withoutPendingDelegation),
      }),
    /renderer_runtime_inbox source does not contain its reviewed entrypoint anchor: crates\/orca-tui\/src\/renderer_loop\.rs/,
  );
}

{
  const relativePath = "crates/orca-tui/src/renderer_runtime_inbox.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  for (const [label, pattern, replacement, preserved] of [
    [
      "receiver retention",
      /events:\s*TuiEventReceiver,/,
      "events: RemovedTuiEventReceiver,",
      /use\s+crate::channels::TuiEventReceiver;/,
    ],
    [
      "receiver construction",
      /Self\s*\{\s*events,\s*buffered:\s*Mutex::new\(None\),\s*\}/,
      "Self { events: removed_receiver(events), buffered: Mutex::new(None) }",
      /RendererRuntimeInboxOwner::new\(event_rx\)/,
    ],
    [
      "nonblocking pending iteration",
      /self\.events\.try_iter\(\)/,
      "removed_nonblocking_iteration()",
      /pending_events_preserve_fifo_partial_consumption_and_receiver_identity/,
    ],
    [
      "explicit receiver close",
      /drop\(self\.events\);/,
      "removed_receiver_close(self.events);",
      /shutdown_releases_a_capacity_blocked_runtime_producer/,
    ],
  ]) {
    const withoutProductionPath = source.replace(pattern, replacement);
    assert.notEqual(
      withoutProductionPath,
      source,
      `${label} fixture must remove its production owner path`,
    );
    assert.match(
      withoutProductionPath,
      preserved,
      `${label} fixture must preserve a masking import or owner test`,
    );
    expectFailure(
      `renderer runtime inbox validation rejects removed ${label} while masking references remain`,
      () =>
        validateCurrentInventories(cloneManifest(), {
          repoRoot,
          sourceOverrides: sourceOverride(relativePath, withoutProductionPath),
        }),
      /renderer_runtime_inbox source does not contain its reviewed entrypoint anchor: crates\/orca-tui\/src\/renderer_runtime_inbox\.rs/,
    );
  }
}

{
  const relativePath = "crates/orca-tui/src/renderer_loop.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  for (const [label, pattern, replacement, preserved] of [
    [
      "owner construction",
      /RendererIterationEventRouter::new\s*\(/,
      "RemovedIterationEventRouter::new(",
      /use\s+crate::renderer_event_router::RendererIterationEventRouter;/,
    ],
    [
      "iteration delegation",
      /\.route\(event,\s*Instant::now\(\),/,
      ".removed_route(event, Instant::now(),",
      /RendererIterationEventRouter::new/,
    ],
  ]) {
    const withoutProductionPath = source.replace(pattern, replacement);
    assert.notEqual(
      withoutProductionPath,
      source,
      `${label} fixture must remove its production loop path`,
    );
    assert.match(
      withoutProductionPath,
      preserved,
      `${label} fixture must preserve a masking owner reference`,
    );
    expectFailure(
      `renderer event routing validation rejects removed ${label} while owner references remain`,
      () =>
        validateCurrentInventories(cloneManifest(), {
          repoRoot,
          sourceOverrides: sourceOverride(relativePath, withoutProductionPath),
        }),
      /renderer_event_routing source does not contain its reviewed entrypoint anchor: crates\/orca-tui\/src\/renderer_loop\.rs/,
    );
  }
}

{
  const relativePath = "crates/orca-tui/src/renderer_event_router.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  for (const [label, pattern, replacement, preserved] of [
    [
      "route entry",
      /pub\(crate\)\s+fn\s+route\s*\(/,
      "pub(crate) fn removed_route(",
      /RendererIterationEventRouter::new/,
    ],
    [
      "input branch",
      /IterationEvent::Input\(input\)\s*=>/,
      "RemovedInputEvent(input) =>",
      /RendererInputRouter::new/,
    ],
    [
      "runtime branch",
      /IterationEvent::Runtime\(tui_event\)\s*=>/,
      "RemovedRuntimeEvent(tui_event) =>",
      /self\.runtime\.handle/,
    ],
    [
      "runtime continuation",
      /Ok\(None\)/,
      "Ok(Some(removed_runtime_exit_code()))",
      /runtime_event_delegates_once_and_never_fabricates_an_exit/,
    ],
  ]) {
    const withoutProductionPath = source.replace(pattern, replacement);
    assert.notEqual(
      withoutProductionPath,
      source,
      `${label} fixture must remove its production owner path`,
    );
    assert.match(
      withoutProductionPath,
      preserved,
      `${label} fixture must preserve a masking lower-owner or test reference`,
    );
    expectFailure(
      `renderer event routing validation rejects removed ${label} while masking references remain`,
      () =>
        validateCurrentInventories(cloneManifest(), {
          repoRoot,
          sourceOverrides: sourceOverride(relativePath, withoutProductionPath),
        }),
      /renderer_event_routing source does not contain its reviewed entrypoint anchor: crates\/orca-tui\/src\/renderer_event_router\.rs/,
    );
  }
}

{
  const relativePath = "crates/orca-tui/src/renderer_loop.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  const withoutOwnerCall = source.replace(
    /\bframe\.prepare_iteration\s*\(/,
    "frame.removed_prepare_iteration(",
  );
  assert.notEqual(
    withoutOwnerCall,
    source,
    "renderer frame fixture must remove the production loop caller",
  );
  assert.match(
    withoutOwnerCall,
    /frame:\s*RendererFrameOwner::new/,
    "renderer frame fixture must preserve the owner import and construction",
  );
  expectFailure(
    "renderer frame validation rejects a removed loop caller while the owner construction remains",
    () =>
      validateCurrentInventories(cloneManifest(), {
        repoRoot,
        sourceOverrides: sourceOverride(relativePath, withoutOwnerCall),
      }),
    /renderer_frame source does not contain its reviewed entrypoint anchor: crates\/orca-tui\/src\/renderer_loop\.rs/,
  );
}

{
  const relativePath = "crates/orca-tui/src/renderer_frame.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  for (const [label, pattern, replacement, preserved, expected] of [
    [
      "iteration preparation",
      /state\.poll_edit_highlight_results\(\)/,
      "state.removed_poll_edit_highlight_results()",
      /fn\s+prepare_iteration/,
      /renderer_frame source does not contain its reviewed entrypoint anchor: crates\/orca-tui\/src\/renderer_frame\.rs/,
    ],
    [
      "clipboard consumption",
      /state\.viewport\.pending_clipboard_copy\.take\(\)/,
      "state.viewport.pending_clipboard_copy.removed_take()",
      /pending_clipboard_copy/,
      /(?:terminal_clipboard_notifications|renderer_frame) source does not contain its reviewed entrypoint anchor: crates\/orca-tui\/src\/renderer_frame\.rs/,
    ],
    [
      "pending presentation output",
      /write_pending\(terminal,\s*presentation,\s*state\.status\);/,
      "removed_pending_output(terminal, presentation, state.status);",
      /WritePending/,
      /renderer_frame source does not contain its reviewed entrypoint anchor: crates\/orca-tui\/src\/renderer_frame\.rs/,
    ],
    [
      "terminal draw",
      /terminal\s*\.draw\(/,
      "terminal.removed_draw(",
      /\.draw\(/,
      /renderer_frame source does not contain its reviewed entrypoint anchor: crates\/orca-tui\/src\/renderer_frame\.rs/,
    ],
    [
      "successful draw acknowledgement",
      /self\.scheduler\.did_draw\(draw_at\);/,
      "self.scheduler.removed_did_draw(draw_at);",
      /scheduler\.did_draw\(initial_draw_at\)/,
      /renderer_frame source does not contain its reviewed entrypoint anchor: crates\/orca-tui\/src\/renderer_frame\.rs/,
    ],
  ]) {
    const withoutProductionPath = source.replace(pattern, replacement);
    assert.notEqual(
      withoutProductionPath,
      source,
      `${label} fixture must remove its production path`,
    );
    assert.match(
      withoutProductionPath,
      preserved,
      `${label} fixture must preserve a masking import, parameter, constructor, or test reference`,
    );
    expectFailure(
      `renderer frame validation rejects removed ${label} while masking references remain`,
      () =>
        validateCurrentInventories(cloneManifest(), {
          repoRoot,
          sourceOverrides: sourceOverride(relativePath, withoutProductionPath),
        }),
      expected,
    );
  }
}

{
  const relativePath = "crates/orca-tui/src/app.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  for (const [label, pattern, replacement, preserved] of [
    [
      "pending owner construction",
      /PendingTerminalSession::start\(/,
      "PendingTerminalSession::removed_start(",
      /use\s+crate::terminal_session::PendingTerminalSession/,
    ],
    [
      "agent startup failure route",
      /pending_terminal_session\.fail_after_agent_startup\(error\)/,
      "pending_terminal_session.removed_agent_failure_route(error)",
      /pending_terminal_session\.activate\(\)/,
    ],
    [
      "terminal activation",
      /pending_terminal_session\.activate\(\)/,
      "pending_terminal_session.removed_activate()",
      /PendingTerminalSession/,
    ],
  ]) {
    const withoutProductionPath = source.replace(pattern, replacement);
    assert.notEqual(
      withoutProductionPath,
      source,
      `${label} fixture must remove its production app path`,
    );
    assert.match(
      withoutProductionPath,
      preserved,
      `${label} fixture must preserve a masking owner reference`,
    );
    expectFailure(
      `terminal session startup validation rejects removed ${label} while owner references remain`,
      () =>
        validateCurrentInventories(cloneManifest(), {
          repoRoot,
          sourceOverrides: sourceOverride(relativePath, withoutProductionPath),
        }),
      /terminal_session_startup source does not contain its reviewed entrypoint anchor: crates\/orca-tui\/src\/app\.rs/,
    );
  }
}

{
  const relativePath = "crates/orca-tui/src/app.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  for (const [label, pattern, replacement, preserved] of [
    [
      "activated-session run delegation",
      /terminal_session\.run\(/,
      "removed_terminal_session_run(",
      /pending_terminal_session\.activate\(\)/,
    ],
    [
      "bootstrap status and shared context delegation",
      /state\.status,\s*\(&mut state, &mut textarea\),/,
      "removed_initial_status, (&mut state, &mut textarea),",
      /ui::render\(/,
    ],
    [
      "first-frame render delegation",
      /ui::render\(f, state, textarea, theme\)/,
      "removed_first_frame_render(f, state, textarea, theme)",
      /RendererLoopOwner::new\(/,
    ],
    [
      "activation error folding",
      /(Ok\(terminal_session\)\s*=>\s*terminal_session\.run\([\s\S]*?\),\s*)Err\(error\)\s*=>\s*Err\(error\),(\s*\};\s*let\s+exit_code\s*=\s*finish_tui_run)/,
      "$1Err(error) => return Err(error),$2",
      /finish_tui_run\(/,
    ],
  ]) {
    const withoutProductionPath = source.replace(pattern, replacement);
    assert.notEqual(
      withoutProductionPath,
      source,
      `${label} fixture must remove its production app path`,
    );
    assert.match(
      withoutProductionPath,
      preserved,
      `${label} fixture must preserve a masking lifecycle reference`,
    );
    expectFailure(
      `terminal session lifecycle validation rejects removed ${label} while masking references remain`,
      () =>
        validateCurrentInventories(cloneManifest(), {
          repoRoot,
          sourceOverrides: sourceOverride(relativePath, withoutProductionPath),
        }),
      /terminal_session_lifecycle source does not contain its reviewed entrypoint anchor: crates\/orca-tui\/src\/app\.rs/,
    );
  }

  const withRestoredAppInitializer = `${source}\nfn restored_app_initializer() { initialize_terminal_presentation(); }\n`;
  expectFailure(
    "terminal session lifecycle validation rejects a restored direct app initializer",
    () =>
      validateCurrentInventories(cloneManifest(), {
        repoRoot,
        sourceOverrides: sourceOverride(relativePath, withRestoredAppInitializer),
      }),
    /terminal_session_lifecycle source does not contain its reviewed entrypoint anchor: crates\/orca-tui\/src\/app\.rs/,
  );
}

{
  const relativePath = "crates/orca-tui/src/terminal_session.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  for (const [label, pattern, replacement, preserved] of [
    [
      "activated resource retention",
      /terminal:\s*Terminal,/,
      "terminal: RemovedTerminal,",
      /ActivatedTerminalSession::<Vec<&str>,\s*Vec<&str>>/,
    ],
    [
      "body cleanup scope",
      /with_terminal_presentation_cleanup\(/,
      "removed_terminal_presentation_cleanup(",
      /use\s+crate::presentation::\{/,
    ],
    [
      "initializer before renderer body",
      /initialize\(terminal, presentation, &theme, &mut context\)\?;/,
      "skipped_bootstrap(terminal, presentation, &theme, &mut context)?;",
      /body\(terminal, presentation, &input_wake, &theme, &mut context\)/,
    ],
    [
      "production presentation initializer",
      /initialize_terminal_presentation\(\s*terminal,/,
      "removed_terminal_presentation_initializer(terminal,",
      /use\s+crate::presentation::\{[\s\S]*?initialize_terminal_presentation/,
    ],
    [
      "initial pending title",
      /\.write_pending\(terminal\.backend_mut\(\)\.inner_mut\(\), initial_status\)/,
      ".removed_write_pending(terminal.backend_mut().inner_mut(), initial_status)",
      /initialize_terminal_presentation\(/,
    ],
    [
      "initial draw delegation",
      /draw_initial\(terminal, theme, context\)/,
      "removed_initial_draw(terminal, theme, context)",
      /initialize_terminal_presentation\(/,
    ],
    [
      "total presentation finish",
      /finish_terminal_presentation\(/,
      "removed_total_finish(",
      /activated_session_owns_input_wake_body_and_total_cleanup/,
    ],
    [
      "production input finish",
      /(self\.run_with\([\s\S]*?\r?\n\s*)InputRuntime::finish,(\r?\n\s*\)\r?\n\s*\})/,
      "$1removed_input_finish,$2",
      /finish_startup_failure_with\(&mut self\.input_runtime,\s*error,\s*InputRuntime::finish\)/,
    ],
  ]) {
    const withoutProductionPath = source.replace(pattern, replacement);
    assert.notEqual(
      withoutProductionPath,
      source,
      `${label} fixture must remove its production terminal-session path`,
    );
    assert.match(
      withoutProductionPath,
      preserved,
      `${label} fixture must preserve a masking owner, import, or test reference`,
    );
    expectFailure(
      `terminal session lifecycle validation rejects removed ${label} while masking references remain`,
      () =>
        validateCurrentInventories(cloneManifest(), {
          repoRoot,
          sourceOverrides: sourceOverride(relativePath, withoutProductionPath),
        }),
      /terminal_session_lifecycle source does not contain its reviewed entrypoint anchor: crates\/orca-tui\/src\/terminal_session\.rs/,
    );
  }
}

{
  const relativePath = "crates/orca-tui/src/presentation.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  for (const [label, pattern, replacement, preserved] of [
    [
      "recorded reset result",
      /let\s+reset_result\s*=\s*reset_title\(&mut terminal\);/,
      "reset_title(&mut terminal)?; let reset_result = Ok(());",
      /reset_failure_still_drops_terminal_and_finishes_input/,
    ],
    [
      "terminal drop before input finish",
      /drop_terminal\(terminal\);\s*let\s+finish_result\s*=\s*finish_input\(\);/,
      "let finish_result = finish_input(); drop_terminal(terminal);",
      /presentation_exit_resets_drops_then_finishes_input/,
    ],
    [
      "reset error precedence",
      /reset_result\.and\(finish_result\)/,
      "finish_result.and(reset_result)",
      /reset_failure_still_drops_terminal_and_finishes_input/,
    ],
    [
      "body error precedence",
      /Err\(error\)\s*=>\s*Err\(error\),\s*Ok\(value\)\s*=>\s*cleanup_result\.map\(\|\(\)\|\s*value\),/,
      "Err(error) => cleanup_result.and(Err(error)), Ok(value) => Ok(value),",
      /presentation_exit_cleanup_runs_after_body_error/,
    ],
  ]) {
    const withoutProductionPath = source.replace(pattern, replacement);
    assert.notEqual(
      withoutProductionPath,
      source,
      `${label} fixture must remove or reorder its production presentation path`,
    );
    assert.match(
      withoutProductionPath,
      preserved,
      `${label} fixture must preserve masking presentation evidence`,
    );
    expectFailure(
      `terminal session lifecycle validation rejects removed ${label} while tests remain`,
      () =>
        validateCurrentInventories(cloneManifest(), {
          repoRoot,
          sourceOverrides: sourceOverride(relativePath, withoutProductionPath),
        }),
      /terminal_session_lifecycle source does not contain its reviewed entrypoint anchor: crates\/orca-tui\/src\/presentation\.rs/,
    );
  }
}

{
  const relativePath = "crates/orca-tui/src/tui_run_lifecycle.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  for (const [label, pattern, replacement, preserved] of [
    [
      "renderer-inbox-agent shutdown order",
      /shutdown_renderer\(\);\s*shutdown_inbox\(\);\s*let\s+agent_result\s*=\s*shutdown_agent\(\);/,
      "shutdown_inbox(); shutdown_renderer(); let agent_result = shutdown_agent();",
      /renderer_error_still_runs_all_shutdown_and_remains_primary/,
    ],
    [
      "renderer error precedence",
      /Err\(error\)\s*=>\s*Err\(error\),/,
      "Err(_) => agent_result.and(Err(io::Error::other(\"removed renderer error\"))),",
      /renderer failed/,
    ],
    [
      "agent error propagation after renderer success",
      /Ok\(value\)\s*=>\s*agent_result\.map\(\|\(\)\|\s*value\),/,
      "Ok(value) => Ok(value),",
      /successful_renderer_returns_agent_shutdown_error_after_all_cleanup/,
    ],
  ]) {
    const withoutProductionPath = source.replace(pattern, replacement);
    assert.notEqual(
      withoutProductionPath,
      source,
      `${label} fixture must remove or reorder its production lifecycle path`,
    );
    assert.match(
      withoutProductionPath,
      preserved,
      `${label} fixture must preserve masking lifecycle test evidence`,
    );
    expectFailure(
      `terminal session lifecycle validation rejects removed ${label} while tests remain`,
      () =>
        validateCurrentInventories(cloneManifest(), {
          repoRoot,
          sourceOverrides: sourceOverride(relativePath, withoutProductionPath),
        }),
      /terminal_session_lifecycle source does not contain its reviewed entrypoint anchor: crates\/orca-tui\/src\/tui_run_lifecycle\.rs/,
    );
  }
}

{
  const relativePath = "crates/orca-tui/src/terminal_session.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  for (const [label, pattern, replacement, preserved] of [
    [
      "production input start",
      /InputRuntime::start\(/,
      "InputRuntime::removed_start(",
      /InputRuntime::finish/,
    ],
    [
      "agent failure finish delegation",
      /finish_startup_failure_with\(&mut self\.input_runtime,\s*error,\s*InputRuntime::finish\)/,
      "removed_finish_route(&mut self.input_runtime, error, InputRuntime::finish)",
      /finish_startup_failure_with::<\(\), _>/,
    ],
    [
      "terminal construction",
      /InlineTerminal::new,/,
      "InlineTerminal::removed_new,",
      /activate_terminal_session_with\(/,
    ],
    [
      "startup clear",
      /InlineTerminal::new,\s*clear_terminal,/,
      "InlineTerminal::new, removed_clear_terminal,",
      /clear_calls/,
    ],
  ]) {
    const withoutProductionPath = source.replace(pattern, replacement);
    assert.notEqual(
      withoutProductionPath,
      source,
      `${label} fixture must remove its production owner path`,
    );
    assert.match(
      withoutProductionPath,
      preserved,
      `${label} fixture must preserve a masking type, helper, or test reference`,
    );
    expectFailure(
      `terminal session startup validation rejects removed ${label} while masking references remain`,
      () =>
        validateCurrentInventories(cloneManifest(), {
          repoRoot,
          sourceOverrides: sourceOverride(relativePath, withoutProductionPath),
        }),
      /terminal_session_startup source does not contain its reviewed entrypoint anchor: crates\/orca-tui\/src\/terminal_session\.rs/,
    );
  }
}

{
  const relativePath = "crates/orca-tui/src/terminal_session.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  const withoutOwnerConstruction = source.replace(
    /RendererInputWakeOwner::new\(input_receivers,\s*max_input_events\)/,
    "RemovedInputWakeOwner::new(input_receivers, max_input_events)",
  );
  assert.notEqual(
    withoutOwnerConstruction,
    source,
    "renderer input wake fixture must remove production terminal-session construction",
  );
  assert.match(
    withoutOwnerConstruction,
    /use\s+crate::renderer_input_wake::RendererInputWakeOwner;/,
    "renderer input wake fixture must preserve the masking owner import",
  );
  expectFailure(
    "renderer input wake validation rejects removed terminal-session construction while the import remains",
    () =>
      validateCurrentInventories(cloneManifest(), {
        repoRoot,
        sourceOverrides: sourceOverride(relativePath, withoutOwnerConstruction),
      }),
    /renderer_input_wake source does not contain its reviewed entrypoint anchor: crates\/orca-tui\/src\/terminal_session\.rs/,
  );
}

{
  const relativePath = "crates/orca-tui/src/renderer_loop.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  const withoutOwnerCall = source.replace(
    /input_wake\.receive\s*\(/,
    "input_wake.removed_receive(",
  );
  assert.notEqual(
    withoutOwnerCall,
    source,
    "renderer input wake fixture must remove the production loop caller",
  );
  assert.match(
    withoutOwnerCall,
    /RendererInputWakeOwner/,
    "renderer input wake fixture must preserve the masking owner import and field",
  );
  expectFailure(
    "renderer input wake validation rejects a removed loop caller while owner references remain",
    () =>
      validateCurrentInventories(cloneManifest(), {
        repoRoot,
        sourceOverrides: sourceOverride(relativePath, withoutOwnerCall),
      }),
    /renderer_input_wake source does not contain its reviewed entrypoint anchor: crates\/orca-tui\/src\/renderer_loop\.rs/,
  );
}

{
  const relativePath = "crates/orca-tui/src/renderer_input_wake.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  for (const [label, pattern, replacement, preserved] of [
    [
      "receiver transfer",
      /receivers\.into_parts\(\)/,
      "receivers.removed_into_parts()",
      /pub\(crate\)\s+fn\s+new/,
    ],
    [
      "priority selection",
      /receive_prioritized_input_or_control\(/,
      "removed_priority_selection(",
      /pub\(crate\)\s+fn\s+receive/,
    ],
    [
      "motion filtering",
      /filter\(should_queue_input_event\)/,
      "removed_motion_filter()",
      /should_queue_input_event/,
    ],
    [
      "first suspend acknowledgement",
      /acknowledge\.send\(\(\)\)\.map_err\(/,
      "removed_first_ack.map_err(",
      /acknowledged\.blocking_recv/,
    ],
    [
      "resumed callback",
      /Ok\(InputControl::Resumed\)\s*=>\s*\{\s*resume\(\)\?;/,
      "Ok(InputControl::Resumed) => { removed_resume();",
      /resume failed/,
    ],
    [
      "repeated suspend acknowledgement",
      /Ok\(InputControl::Suspend\s*\{\s*acknowledge\s*\}\)\s*=>\s*\{\s*let _ = acknowledge\.send\(\(\)\);/,
      "Ok(InputControl::Suspend { acknowledge }) => { removed_repeat_ack();",
      /InputControl::Suspend \{/,
    ],
    [
      "suspended disconnect",
      /terminal input runtime disconnected while suspended/,
      "removed_suspended_disconnect",
      /suspended_control_disconnect_keeps_exact_error/,
    ],
    [
      "ordinary disconnect",
      /terminal input runtime disconnected"/,
      "removed ordinary disconnect",
      /disconnected_control_wake_keeps_exact_error/,
    ],
  ]) {
    const withoutProductionPath = source.replace(pattern, replacement);
    assert.notEqual(
      withoutProductionPath,
      source,
      `${label} fixture must remove its production owner path`,
    );
    assert.match(
      withoutProductionPath,
      preserved,
      `${label} fixture must preserve a masking owner or test reference`,
    );
    expectFailure(
      `renderer input wake validation rejects removed ${label} while masking references remain`,
      () =>
        validateCurrentInventories(cloneManifest(), {
          repoRoot,
          sourceOverrides: sourceOverride(relativePath, withoutProductionPath),
        }),
      /renderer_input_wake source does not contain its reviewed entrypoint anchor: crates\/orca-tui\/src\/renderer_input_wake\.rs/,
    );
  }
}

{
  const relativePath = "crates/orca-tui/src/renderer_event_router.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  const withoutOwnerCall = source.replace(
    /RendererInputRouter::new\s*\(/,
    "RemovedInputRouter::new(",
  );
  assert.notEqual(
    withoutOwnerCall,
    source,
    "renderer input routing fixture must remove the production event-router delegation",
  );
  assert.match(
    withoutOwnerCall,
    /use\s+crate::renderer_input_router::RendererInputRouter;/,
    "renderer input routing fixture must preserve the masking owner import",
  );
  expectFailure(
    "renderer input routing validation rejects removed event-router delegation while the import remains",
    () =>
      validateCurrentInventories(cloneManifest(), {
        repoRoot,
        sourceOverrides: sourceOverride(relativePath, withoutOwnerCall),
      }),
    /renderer_input_routing source does not contain its reviewed entrypoint anchor: crates\/orca-tui\/src\/renderer_event_router\.rs/,
  );
}

{
  const relativePath = "crates/orca-tui/src/renderer_input_router.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  for (const [label, pattern, replacement, preserved] of [
    [
      "scroll flush order",
      /handle_scroll_lines\(self\.state,\s*lines,\s*now\);/,
      "removed_scroll(self.state, lines, now);",
      /scroll_flushes_insert_escape_and_cancels_pending_vim_command_first/,
    ],
    [
      "positioned wheel routing",
      /self\.route_scroll\(\s*lines,\s*Some\(ratatui::layout::Position::new\(column,\s*row\)\),\s*now,?\s*\);/,
      "removed_positioned_wheel(lines, column, row, now);",
      /scroll_flushes_insert_escape_and_cancels_pending_vim_command_first/,
    ],
    [
      "focus short circuit",
      /if\s+consume_focus_event\(&event,\s*self\.presentation\)\s*\{/,
      "if removed_focus_event(&event, self.presentation) {",
      /focus_is_consumed_before_other_semantic_routing/,
    ],
    [
      "insert escape resolution",
      /&&\s+resolve_pending_insert_escape_before_routing\(\s*&event,/,
      "&& removed_insert_escape_resolution(\n                    &event,",
      /resolve_pending_insert_escape_before_routing/,
    ],
    [
      "paste preflush",
      /if\s+!surface_owns_input\s+&&\s+matches!\(event,\s*Event::Paste\(_\)\)\s*\{\s*flush_pending_insert_escape_before_non_key\(/,
      "if !surface_owns_input && matches!(event, Event::Paste(_)) {\n                    removed_paste_preflush(",
      /paste_flushes_insert_escape_before_paste_ownership/,
    ],
    [
      "resize short circuit",
      /if\s+handle_resize_event\(&event,\s*self\.state\)\s*\{/,
      "if removed_resize_event(&event, self.state) {",
      /resize_invalidates_selection_without_key_fallthrough/,
    ],
    [
      "mouse preflush",
      /if\s+!surface_owns_input\s+&&\s+matches!\(event,\s*Event::Mouse\(_\)\)\s*\{\s*flush_pending_insert_escape_before_non_key\(/,
      "if !surface_owns_input && matches!(event, Event::Mouse(_)) {\n                    removed_mouse_preflush(",
      /mouse_confirmation_dispatches_the_selected_plan_action/,
    ],
    [
      "handled mouse cancellation",
      /MouseFlow::Handled\s*=>\s*\{\s*self\.vim_state\.cancel_pending_command\(\);/,
      "MouseFlow::Handled => { removed_mouse_cancel();",
      /MouseFlow::Handled/,
    ],
    [
      "synthetic Enter direct status routing",
      /return\s+self\.route_status_key\(&event,\s*&key,\s*&mut\s+clear_terminal\);/,
      "return removed_synthetic_status(&event, &key, &mut clear_terminal);",
      /KeyEvent::new\(KeyCode::Enter,\s*KeyModifiers::NONE\)/,
    ],
    [
      "real key preflight",
      /match\s+handle_key_event_preflight\(\s*\*key,/,
      "match removed_key_preflight(\n                    *key,",
      /handle_key_event_preflight/,
    ],
    [
      "preflight exit folding",
      /KeyEventFlow::Exit\(code\)\s*=>\s*return\s+Ok\(Some\(code\)\),/,
      "KeyEventFlow::Exit(code) => return removed_preflight_exit(code),",
      /KeyEventFlow::Exit/,
    ],
    [
      "status exit folding",
      /StatusKeyFlow::Exit\(code\)\s*=>\s*Ok\(Some\(code\)\),/,
      "StatusKeyFlow::Exit(code) => removed_status_exit(code),",
      /StatusKeyFlow::Exit/,
    ],
  ]) {
    const withoutProductionPath = source.replace(pattern, replacement);
    assert.notEqual(
      withoutProductionPath,
      source,
      `${label} fixture must remove its production owner path`,
    );
    assert.match(
      withoutProductionPath,
      preserved,
      `${label} fixture must preserve a masking import, branch, or owner test`,
    );
    expectFailure(
      `renderer input routing validation rejects removed ${label} while masking references remain`,
      () =>
        validateCurrentInventories(cloneManifest(), {
          repoRoot,
          sourceOverrides: sourceOverride(relativePath, withoutProductionPath),
        }),
      /renderer_input_routing source does not contain its reviewed entrypoint anchor: crates\/orca-tui\/src\/renderer_input_router\.rs/,
    );
  }
}

{
  const relativePath = "crates/orca-tui/src/app.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  const withoutOwnerConstruction = source.replace(
    /RendererInteractionAckOwner::new\(agent_runtime\.interaction_ack_receiver\(\)\)/,
    "RemovedInteractionAckOwner::new(agent_runtime.interaction_ack_receiver())",
  );
  assert.notEqual(
    withoutOwnerConstruction,
    source,
    "renderer interaction acknowledgement fixture must remove app construction",
  );
  assert.match(
    withoutOwnerConstruction,
    /use\s+crate::renderer_interaction_acks::RendererInteractionAckOwner;/,
    "renderer interaction acknowledgement fixture must preserve the masking import",
  );
  expectFailure(
    "renderer interaction acknowledgement validation rejects removed app construction while the import remains",
    () =>
      validateCurrentInventories(cloneManifest(), {
        repoRoot,
        sourceOverrides: sourceOverride(relativePath, withoutOwnerConstruction),
      }),
    /renderer_interaction_acks source does not contain its reviewed entrypoint anchor: crates\/orca-tui\/src\/app\.rs/,
  );
}

{
  const relativePath = "crates/orca-tui/src/renderer_loop.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  for (const [label, pattern, replacement, preserved] of [
    [
      "owner drain",
      /if\s+interaction_acks\.drain\(/,
      "if interaction_acks.removed_drain(",
      /RendererInteractionAckOwner/,
    ],
    [
      "nonempty batch dirty marking",
      /if\s+interaction_acks\.drain\(state,\s*textarea,\s*vim_state,\s*theme\)\s*\{\s*frame\.mark_dirty\(\);\s*\}/,
      "if interaction_acks.drain(state, textarea, vim_state, theme) { removed_ack_dirty(); }",
      /frame\.mark_dirty\(\)/,
    ],
  ]) {
    const withoutProductionPath = source.replace(pattern, replacement);
    assert.notEqual(
      withoutProductionPath,
      source,
      `${label} fixture must remove its production loop path`,
    );
    assert.match(
      withoutProductionPath,
      preserved,
      `${label} fixture must preserve a masking owner or unrelated dirty call`,
    );
    expectFailure(
      `renderer interaction acknowledgement validation rejects removed ${label} while masking references remain`,
      () =>
        validateCurrentInventories(cloneManifest(), {
          repoRoot,
          sourceOverrides: sourceOverride(relativePath, withoutProductionPath),
        }),
      /renderer_interaction_acks source does not contain its reviewed entrypoint anchor: crates\/orca-tui\/src\/renderer_loop\.rs/,
    );
  }
}

{
  const relativePath = "crates/orca-tui/src/renderer_interaction_acks.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  for (const [label, pattern, replacement, preserved] of [
    [
      "receiver retention",
      /acknowledgements:\s*Receiver<InteractionResponseAck>,/,
      "acknowledgements: RemovedInteractionAckReceiver,",
      /Receiver<InteractionResponseAck>/,
    ],
    [
      "receiver construction",
      /Self\s*\{\s*acknowledgements\s*\}/,
      "Self { acknowledgements: removed_receiver(acknowledgements) }",
      /RendererInteractionAckOwner::new\(ack_rx\)/,
    ],
    [
      "nonblocking queue iteration",
      /self\.acknowledgements\.try_iter\(\)/,
      "removed_nonblocking_iteration()",
      /empty_and_disconnected_drains_are_inert/,
    ],
    [
      "existing reducer delegation",
      /handle_interaction_response_ack\(acknowledgement,\s*state,\s*textarea,\s*vim_state,\s*theme\);/,
      "removed_ack_reducer(acknowledgement, state, textarea, vim_state, theme);",
      /handle_interaction_response_ack/,
    ],
    [
      "nonempty activity tracking",
      /received\s*=\s*true;/,
      "removed_batch_activity = true;",
      /no_op_acknowledgement_still_reports_batch_activity/,
    ],
    [
      "batch activity return",
      /\r?\n\s*received\r?\n\s*\}\r?\n\}/,
      "\n        removed_batch_result\n    }\n}",
      /assert!\(fixture\.drain\(&owner\)\)/,
    ],
  ]) {
    const withoutProductionPath = source.replace(pattern, replacement);
    assert.notEqual(
      withoutProductionPath,
      source,
      `${label} fixture must remove its production owner path`,
    );
    assert.match(
      withoutProductionPath,
      preserved,
      `${label} fixture must preserve a masking import, helper, or owner test`,
    );
    expectFailure(
      `renderer interaction acknowledgement validation rejects removed ${label} while masking references remain`,
      () =>
        validateCurrentInventories(cloneManifest(), {
          repoRoot,
          sourceOverrides: sourceOverride(relativePath, withoutProductionPath),
        }),
      /renderer_interaction_acks source does not contain its reviewed entrypoint anchor: crates\/orca-tui\/src\/renderer_interaction_acks\.rs/,
    );
  }
}

{
  const relativePath = "crates/orca-tui/src/app.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  for (const [label, pattern, replacement, preserved] of [
    [
      "owner construction",
      /RendererLoopOwner::new\s*\(/,
      "RemovedLoopOwner::new(",
      /use\s+crate::renderer_loop::RendererLoopOwner;/,
    ],
    [
      "owner run delegation",
      /(\r?\n\s*&workspace_root,\r?\n\s*\)\r?\n\s*)\.run\s*\(/,
      "$1.removed_run(",
      /RendererLoopOwner::new/,
    ],
  ]) {
    const withoutProductionPath = source.replace(pattern, replacement);
    assert.notEqual(
      withoutProductionPath,
      source,
      `${label} fixture must remove its production app path`,
    );
    assert.match(
      withoutProductionPath,
      preserved,
      `${label} fixture must preserve a masking import or constructor`,
    );
    expectFailure(
      `renderer loop validation rejects removed ${label} while masking references remain`,
      () =>
        validateCurrentInventories(cloneManifest(), {
          repoRoot,
          sourceOverrides: sourceOverride(relativePath, withoutProductionPath),
        }),
      /renderer_loop source does not contain its reviewed entrypoint anchor: crates\/orca-tui\/src\/app\.rs/,
    );
  }
}

{
  const relativePath = "crates/orca-tui/src/renderer_loop.rs";
  const source = readFileSync(path.join(repoRoot, relativePath), "utf8");
  for (const [label, pattern, replacement, preserved] of [
    [
      "owner declaration",
      /pub\(crate\)\s+struct\s+RendererLoopOwner/,
      "pub(crate) struct RemovedLoopOwner",
      /RendererLoopOwner::new/,
    ],
    [
      "run entry",
      /pub\(crate\)\s+fn\s+run</,
      "pub(crate) fn removed_run<",
      /pub\(crate\)\s+struct\s+RendererLoopOwner/,
    ],
    [
      "expired insert escape before frame preparation",
      /&&\s+flush_expired_insert_escape\(/,
      "&& removed_expired_insert_escape(",
      /use\s+crate::insert_escape::flush_expired_insert_escape;/,
    ],
    [
      "frame preparation before input wake",
      /let\s+poll_timeout\s*=\s*frame\.prepare_iteration\(now,\s*state,\s*presentation\);[\s\S]*?let\s+mut\s+raw_input\s*=\s*if\s+deferred_input\.is_empty\(\)\s*\{\s*input_wake\.receive\(poll_timeout,\s*\|\|\s*frame\.resume\(terminal,\s*presentation\)\)\?\s*\}\s*else\s*\{\s*std::mem::take\(&mut\s+deferred_input\)\s*\};/,
      "let mut raw_input = if deferred_input.is_empty() { input_wake.receive(poll_timeout, || frame.resume(terminal, presentation))? } else { std::mem::take(&mut deferred_input) };\n            let poll_timeout = frame.prepare_iteration(now, state, presentation);",
      /frame\.prepare_iteration/,
    ],
    [
      "input coalescing distance",
      /coalesce_input_events_with_offsets\(raw_input\.iter\(\)\.cloned\(\),\s*3,/,
      "coalesce_input_events_with_offsets(raw_input.iter().cloned(), 4,",
      /use\s+crate::input_event_actions::\{BatchedInputEvent,\s*coalesce_input_events_with_offsets\};/,
    ],
    [
      "input and runtime admission limits",
      /runtime_inbox\.pending\(\),\s*usize::MAX,\s*max_runtime_events,/,
      "runtime_inbox.pending(), max_runtime_events, usize::MAX,",
      /max_runtime_events:\s*usize/,
    ],
    [
      "composer synchronization after dispatch",
      /runtime\.sync_composer\(/,
      "runtime.removed_sync_composer(",
      /input_exit_syncs_then_skips_presentation/,
    ],
    [
      "exit folding before presentation",
      /if\s+let\s+Some\(code\)\s*=\s*iteration\.exit_code/,
      "if let Some(code) = removed_iteration_exit_code",
      /input_exit_syncs_then_skips_presentation/,
    ],
  ]) {
    const withoutProductionPath = source.replace(pattern, replacement);
    assert.notEqual(
      withoutProductionPath,
      source,
      `${label} fixture must remove or reorder its production loop path`,
    );
    assert.match(
      withoutProductionPath,
      preserved,
      `${label} fixture must preserve a masking owner, lower call, import, or test reference`,
    );
    expectFailure(
      `renderer loop validation rejects removed ${label} while masking references remain`,
      () =>
        validateCurrentInventories(cloneManifest(), {
          repoRoot,
          sourceOverrides: sourceOverride(relativePath, withoutProductionPath),
        }),
      /renderer_loop source does not contain its reviewed entrypoint anchor: crates\/orca-tui\/src\/renderer_loop\.rs/,
    );
  }
}

for (const [label, functionName, parameter, body] of [
  [
    "operation controller shutdown retains runtime authority",
    "synthetic_controller_shutdown",
    "controller: &TuiOperationController",
    "controller.shutdown();",
  ],
  [
    "action dispatcher shutdown retains controller authority",
    "synthetic_dispatcher_shutdown",
    "dispatcher: &mut TuiActionDispatcher",
    "dispatcher.shutdown();",
  ],
  [
    "agent runtime shutdown retains host authority",
    "synthetic_agent_runtime_shutdown",
    "agent_runtime: &mut TuiAgentRuntime",
    "agent_runtime.shutdown();",
  ],
  [
    "pending interaction store insert retains projection authority",
    "synthetic_pending_interaction_insert",
    "store: &RuntimePendingInteractionStore",
    "store.insert(record);",
  ],
]) {
  expectFailure(
    label,
    () =>
      validateCurrentInventories(cloneManifest(), {
        repoRoot,
        sourceOverrides: appSourceOverride(
          `fn ${functionName}(${parameter}) { ${body} }`,
        ),
      }),
    new RegExp(`unlisted mutation-capable TUI entrypoint ${functionName}`),
  );
}

{
  const functionName = "synthetic_broker_pending_insert";
  expectFailure(
    "broker state aliases retain interaction authority",
    () =>
      validateCurrentInventories(cloneManifest(), {
        repoRoot,
        sourceOverrides: appSourceOverride(
          `impl TuiInteractionBroker { fn ${functionName}(&self) { let mut state = self.lock_state(); state.pending.insert(key, pending); } }`,
        ),
      }),
    new RegExp(`unlisted mutation-capable TUI entrypoint ${functionName}`),
  );
}

for (const [family, functionName, body] of [
  ["settings mutation", "synthetic_settings_mutation", "cycle_approval_mode(config, shared_config, state);"],
  ["policy store mutation", "synthetic_policy_mutation", "folder_trust::set_trust(&cwd, TrustLevel::Trusted);"],
  ["memory store mutation", "synthetic_memory_mutation", "orca_runtime::memory::remember_user(&note);"],
  ["credential store mutation", "synthetic_credential_mutation", "save_api_key(&key);"],
  ["UserAction mutation routing", "synthetic_user_action_route", "action_tx.send(UserAction::GoalPause);"],
  ["operation handle control", "synthetic_operation_interrupt", "operation.interrupt();"],
  ["operation UFCS control", "synthetic_operation_ufcs_interrupt", "OperationHandle::interrupt(operation);"],
  ["controller control", "synthetic_controller_interrupt", "controller.interrupt_current();"],
  ["interaction broker response", "synthetic_broker_respond", "controller.broker().respond(&key, response);"],
  ["interaction registration", "synthetic_interaction_register", "control.register_interaction(kind, request_id);"],
  ["Goal pause mutation", "synthetic_goal_pause", "runtime.pause(session_id, revision, now);"],
  ["Goal resume mutation", "synthetic_goal_resume", "runtime.resume(session_id, revision, now);"],
  ["Goal status helper", "synthetic_goal_status", "update_goal_status_for_session(thread, session, status, event_tx);"],
  ["workflow continuation", "synthetic_workflow_continuation", "submit_pending_workflow_notification(state, action_tx, true);"],
  ["task stop mutation", "synthetic_task_stop", "stop_task_for_tui(registry, task_id, event_tx);"],
  ["task foreground mutation", "synthetic_task_foreground", "foreground_task_for_tui(registry, task_id, event_tx);"],
  ["background approval mutation", "synthetic_background_approval", "submit_background_approval_response_for_tui(registry, id, approved, event_tx);"],
  ["session transition", "synthetic_session_transition", "resume_selected_session(state, config, shared, preloaded, clear);"],
  ["catalog mutation", "synthetic_catalog_mutation", "mention_search.install_registry(registry);"],
  ["MCP server reconnect", "synthetic_mcp_reconnect", "registry.reconnect_server(server);"],
  ["MCP prompt expansion", "synthetic_mcp_prompt", "registry.get_prompt(server, prompt, &arguments);"],
  ["input history mutation", "synthetic_input_history", "state.record_prompt(prompt);"],
  ["approval allowlist mutation", "synthetic_allowlist_mutation", "state.approval_allowlist.insert(key);"],
]) {
  expectUnlistedRuntimeMutation(`${family} API is detected`, functionName, body);
}

for (const [label, functionName, body] of [
  [
    "runtime thread direct aliases cannot evade shutdown detection",
    "synthetic_thread_direct_alias",
    "let h = runtime_thread; h.shutdown();",
  ],
  [
    "runtime thread reference aliases cannot evade shutdown detection",
    "synthetic_thread_reference_alias",
    "let h = &runtime_thread; h.shutdown();",
  ],
  [
    "runtime thread clone aliases cannot evade shutdown detection",
    "synthetic_thread_clone_alias",
    "let h = runtime_thread.clone(); h.shutdown();",
  ],
  [
    "runtime thread alias chains cannot evade shutdown detection",
    "synthetic_thread_alias_chain",
    "let first = runtime_thread; let h = &first; h.shutdown();",
  ],
  [
    "runtime host aliases cannot evade shutdown detection",
    "synthetic_host_alias",
    "let h = host.clone(); h.shutdown();",
  ],
  [
    "Goal runtime direct aliases cannot evade pause detection",
    "synthetic_goal_direct_alias",
    "let g = runtime; g.pause(session_id, revision, now);",
  ],
  [
    "Goal runtime reference aliases cannot evade resume detection",
    "synthetic_goal_reference_alias",
    "let g = &runtime; g.resume(session_id, revision, now);",
  ],
  [
    "Goal runtime clone alias chains cannot evade clear detection",
    "synthetic_goal_clone_alias_chain",
    "let first = goal_runtime.clone(); let g = first; g.clear(session_id);",
  ],
  [
    "GoalRuntimeHandle UFCS mutations are detected",
    "synthetic_goal_ufcs",
    "GoalRuntimeHandle::pause(&runtime, session_id, revision, now);",
  ],
  [
    "interaction broker aliases cannot evade response detection",
    "synthetic_broker_alias",
    "let interactions = controller.broker(); interactions.respond(&key, response);",
  ],
  [
    "task registry aliases cannot evade stop detection",
    "synthetic_task_registry_alias",
    "let tasks = task_registry.clone(); tasks.request_stop(task_id);",
  ],
  [
    "task registry aliases cannot evade approval settlement detection",
    "synthetic_approval_registry_alias",
    "let tasks = &task_registry; tasks.finish_denied_pending_tool_approval(task_id);",
  ],
  [
    "approval allowlist aliases cannot evade insert detection",
    "synthetic_allowlist_alias",
    "let allowlist = &mut state.approval_allowlist; allowlist.insert(key);",
  ],
]) {
  expectUnlistedRuntimeMutation(label, functionName, body);
}

for (const [label, functionName, body] of [
  [
    "runtime thread clone receiver chains cannot evade shutdown detection",
    "synthetic_thread_clone_receiver_chain",
    "runtime_thread.clone().shutdown();",
  ],
  [
    "parenthesized runtime thread clone chains cannot evade shutdown detection",
    "synthetic_parenthesized_thread_clone_chain",
    "(runtime_thread.clone()).shutdown();",
  ],
  [
    "associated Arc clone chains cannot evade shutdown detection",
    "synthetic_arc_clone_chain",
    "Arc::clone(&runtime_thread).shutdown();",
  ],
  [
    "parenthesized runtime thread references cannot evade shutdown detection",
    "synthetic_parenthesized_thread_reference",
    "(&runtime_thread).shutdown();",
  ],
  [
    "Goal runtime clone receiver chains cannot evade resume detection",
    "synthetic_goal_clone_receiver_chain",
    "goal_runtime.clone().resume(session_id, revision, now);",
  ],
  [
    "qualified RuntimeThreadHandle UFCS mutations are detected",
    "synthetic_qualified_thread_ufcs",
    "<RuntimeThreadHandle>::shutdown(runtime_thread);",
  ],
  [
    "namespaced qualified RuntimeThreadHandle UFCS mutations are detected",
    "synthetic_namespaced_thread_ufcs",
    "<orca_runtime::RuntimeThreadHandle>::shutdown(runtime_thread);",
  ],
  [
    "qualified GoalRuntimeHandle UFCS mutations are detected",
    "synthetic_qualified_goal_ufcs",
    "<GoalRuntimeHandle>::pause(&runtime, session_id, revision, now);",
  ],
]) {
  expectUnlistedRuntimeMutation(label, functionName, body);
}

for (const [label, functionName, body] of [
  [
    "TuiInteractionBroker self interrupt is mutation authority",
    "synthetic_broker_self_interrupt",
    "self.interrupt(operation_id);",
  ],
  [
    "TuiInteractionBroker self shutdown is mutation authority",
    "synthetic_broker_self_shutdown",
    "self.shutdown();",
  ],
  [
    "TuiInteractionBroker self aliases retain mutation authority",
    "synthetic_broker_self_alias",
    "let broker = self.clone(); broker.shutdown();",
  ],
]) {
  expectFailure(
    label,
    () =>
      validateCurrentInventories(cloneManifest(), {
        repoRoot,
        sourceOverrides: appSourceOverride(
          `impl TuiInteractionBroker { fn ${functionName}(&self) { ${body} } }`,
        ),
      }),
    new RegExp(`unlisted mutation-capable TUI entrypoint ${functionName}`),
  );
}

{
  const unrelatedMethods = `
fn synthetic_unrelated_same_name_methods() {
    let widget = unrelated_widget;
    widget.shutdown();
    let pager = unrelated_pager;
    pager.pause(session_id, revision, now);
}`;
  expectFailure(
    "unrelated same-name methods require an explicit harmless classification",
    () =>
      validateCurrentInventories(cloneManifest(), {
        repoRoot,
        sourceOverrides: appSourceOverride(unrelatedMethods),
      }),
    /unclassified same-name TUI method synthetic_unrelated_same_name_methods/,
  );
}

{
  const cfgTestCalls = `
#[cfg(test)]
fn ignored_cfg_test_helper() {
    runtime_thread.mutate(RuntimeThreadMutation::SetModel(None));
    RuntimeThreadHandle::mutate(runtime_thread, RuntimeThreadMutation::SetModel(None));
    thread.start_turn(request, sink);
    thread.start_turn_with_config(request, sink, config);
    runtime_thread.shutdown();
    RuntimeHost::shutdown(host);
    runtime_thread.launch_workflow(request);
    RuntimeThreadHandle::backtrack_last_user(runtime_thread);
    host.start_thread_with_request(request);
}

#[cfg(test)]
mod ignored_cfg_test_module {
    fn helper() {
        runtime_thread.mutate(RuntimeThreadMutation::SetModel(None));
        thread.start_turn(request, sink);
        runtime_thread.shutdown();
    }
}`;
  assert.doesNotThrow(
    () =>
      validateCurrentInventories(cloneManifest(), {
        repoRoot,
        sourceOverrides: appSourceOverride(cfgTestCalls),
      }),
    "cfg(test) functions and modules do not enter the production mutation baseline",
  );
}

{
  const cfgAllTestCalls = `
#[cfg(all(test, unix))]
fn ignored_cfg_all_test_helper() {
    runtime_thread.mutate(RuntimeThreadMutation::SetModel(None));
    operation.interrupt();
    runtime.pause(session_id, revision, now);
}`;
  assert.doesNotThrow(
    () =>
      validateCurrentInventories(cloneManifest(), {
        repoRoot,
        sourceOverrides: appSourceOverride(cfgAllTestCalls),
      }),
    "cfg(all(test, unix)) functions do not enter the production mutation baseline",
  );
}

for (const [predicate, functionName] of [
  ["any(test, unix)", "synthetic_cfg_any_test"],
  ["not(test)", "synthetic_cfg_not_test"],
]) {
  expectFailure(
    `cfg(${predicate}) remains in the production mutation scan`,
    () =>
      validateCurrentInventories(cloneManifest(), {
        repoRoot,
        sourceOverrides: appSourceOverride(
          `#[cfg(${predicate})] fn ${functionName}() { runtime_thread.mutate(mutation); }`,
        ),
      }),
    new RegExp(`unlisted mutation-capable TUI entrypoint ${functionName}`),
  );
}

{
  const sources = new Map([
    [
      "crates/orca-tui/src/synthetic/file_module/foo.rs",
      "#[cfg(test)] mod tests;",
    ],
    [
      "crates/orca-tui/src/synthetic/file_module/foo/tests.rs",
      "fn ignored_foo_file_tests() { runtime_thread.mutate(mutation); }",
    ],
    [
      "crates/orca-tui/src/synthetic/directory_module/foo/mod.rs",
      "#[cfg(test)] mod tests;",
    ],
    [
      "crates/orca-tui/src/synthetic/directory_module/foo/tests.rs",
      "fn ignored_foo_mod_tests() { runtime_thread.mutate(mutation); }",
    ],
    [
      "crates/orca-tui/src/synthetic/mod_rs_candidate/bar.rs",
      "#[cfg(all(test, unix))] mod tests;",
    ],
    [
      "crates/orca-tui/src/synthetic/mod_rs_candidate/bar/tests/mod.rs",
      "fn ignored_bar_tests_mod() { runtime_thread.mutate(mutation); }",
    ],
    [
      "crates/orca-tui/src/synthetic/crate_root/lib.rs",
      "#[cfg(test)] mod tests;",
    ],
    [
      "crates/orca-tui/src/synthetic/crate_root/tests.rs",
      "fn ignored_crate_root_tests() { runtime_thread.mutate(mutation); }",
    ],
    [
      "crates/orca-tui/src/synthetic/inline/lib.rs",
      "mod outer { mod inner { #[cfg(test)] mod tests; } }",
    ],
    [
      "crates/orca-tui/src/synthetic/inline/outer/inner/tests.rs",
      "fn ignored_nested_inline_tests() { runtime_thread.mutate(mutation); }",
    ],
    [
      "crates/orca-tui/src/synthetic/explicit/lib.rs",
      'mod outer { #[cfg(test)] #[path = "fixtures/custom.rs"] mod tests; }',
    ],
    [
      "crates/orca-tui/src/synthetic/explicit/outer/fixtures/custom.rs",
      "fn ignored_explicit_path_tests() { runtime_thread.mutate(mutation); }",
    ],
    [
      "crates/orca-tui/src/synthetic/explicit_non_mod/foo.rs",
      'mod outer { #[cfg(test)] #[path = "fixtures/custom.rs"] mod tests; }',
    ],
    [
      "crates/orca-tui/src/synthetic/explicit_non_mod/foo/outer/fixtures/custom.rs",
      "fn ignored_explicit_non_mod_path_tests() { runtime_thread.mutate(mutation); }",
    ],
    [
      "crates/orca-tui/src/synthetic/explicit_parent/lib.rs",
      '#[path = "thread_files"] mod outer { #[cfg(test)] #[path = "custom.rs"] mod tests; }',
    ],
    [
      "crates/orca-tui/src/synthetic/explicit_parent/thread_files/custom.rs",
      "fn ignored_explicit_parent_path_tests() { runtime_thread.mutate(mutation); }",
    ],
    [
      "crates/orca-tui/src/synthetic/sibling/foo.rs",
      "#[cfg(test)] mod tests;",
    ],
    [
      "crates/orca-tui/src/synthetic/sibling/foo/tests.rs",
      "fn ignored_nested_sibling_tests() { runtime_thread.mutate(mutation); }",
    ],
    [
      "crates/orca-tui/src/synthetic/sibling/tests.rs",
      "fn synthetic_sibling_production_tests() { runtime_thread.mutate(mutation); }",
    ],
    [
      "crates/orca-tui/src/synthetic/predicate/lib.rs",
      "#[cfg(any(test, unix))] mod tests;",
    ],
    [
      "crates/orca-tui/src/synthetic/predicate/tests.rs",
      "fn synthetic_cfg_any_external_module() { runtime_thread.mutate(mutation); }",
    ],
  ]);
  const syntheticSites = [
    ...validator.scanTuiMutationEntrypoints({
      repoRoot,
      sourcePaths: [...sources.keys()],
      sourceOverrides: sources,
    }),
  ]
    .filter(([site]) => site.includes("/synthetic/"))
    .sort(([left], [right]) => left.localeCompare(right));
  assert.deepEqual(
    syntheticSites,
    [
      [
        "crates/orca-tui/src/synthetic/predicate/tests.rs:synthetic_cfg_any_external_module:thread.mutate",
        1,
      ],
      [
        "crates/orca-tui/src/synthetic/sibling/tests.rs:synthetic_sibling_production_tests:thread.mutate",
        1,
      ],
    ],
    "external cfg(test) module paths follow Rust file, directory, inline, explicit-path, and predicate rules",
  );
}

{
  const appPath = path.join(repoRoot, "crates/orca-tui/src/app.rs");
  const syntheticApp = `${readFileSync(appPath, "utf8")}\n\
// ignored_comment.mutate(RuntimeThreadMutation::SetModel(None));\n\
const IGNORED_LITERAL: &str = ".mutate(";\n`;
  assert.deepEqual(
    [...validator.scanTuiMutationEntrypoints({
      repoRoot,
      sourceOverrides: new Map([["crates/orca-tui/src/app.rs", syntheticApp]]),
    })],
    productionMutationSites,
    "comment and string contents do not create mutation-capable TUI entrypoints",
  );
}

{
  const relativePath = "crates/orca-tui/src/synthetic/scanner.rs";
  const source = String.raw`
trait BodylessDeclarations {
    async fn wait_for<'a>(&'a self, callback: fn(char)) -> Result<(), Error>;
    fn array(&self, bytes: [u8; 32]);
}

#[cfg(all(test, target_os = "windows"))]
#[allow(clippy::let_unit_value)]
fn ignored_test_only<'a>(value: &'a str) {
    let _character = '\u{7b}';
    runtime_thread.mutate(mutation);
}

#[inline(always)]
fn discovered_mixed_syntax<'a>(value: &'a str) {
    let _raw = r###"fn fake() { runtime_thread.mutate(mutation); }"###;
    let _character = '\x7b';
    nested_macro!({ inner_macro!({ value.len() }) });
    /* fn commented() { runtime_thread.mutate(mutation); } */
    runtime_thread.mutate(mutation);
}
`;
  assert.deepEqual(
    [...validator.scanTuiMutationEntrypoints({
      repoRoot,
      sourcePaths: [relativePath],
      sourceOverrides: new Map([[relativePath, source]]),
    })],
    [[`${relativePath}:discovered_mixed_syntax:thread.mutate`, 1]],
    "Rust scanning handles attributes, bodyless declarations, raw strings, nested macro tokens, comments, lifetimes, character literals, and cfg(test)",
  );
}

for (const [relativePath, minimumOccurrences] of [
  [".github/workflows/release.yml", 1],
  [".github/workflows/windows-ci.yml", 2],
]) {
  const workflow = readFileSync(path.join(repoRoot, relativePath), "utf8");
  const fullHistoryCheckouts = workflow.match(
    /- uses: actions\/checkout@v5\r?\n\s+with:\r?\n\s+fetch-depth: 0/g,
  );
  assert.ok(
    (fullHistoryCheckouts?.length ?? 0) >= minimumOccurrences,
    `${relativePath} must fetch full history for every runtime contract job`,
  );
  for (const command of [
    "node scripts/test-validate-runtime-surface-contract.mjs",
    "node scripts/validate-runtime-surface-contract.mjs",
  ]) {
    assert.ok(
      workflow.split(command).length - 1 >= minimumOccurrences,
      `${relativePath} must run ${command} in every required job`,
    );
  }
}

{
  const attributes = readFileSync(path.join(repoRoot, ".gitattributes"), "utf8");
  for (const rule of [
    "docs/superpowers/specs/2026-07-21-runtime-owned-typed-surface-* text eol=lf",
    "docs/superpowers/plans/2026-07-21-runtime-owned-typed-surface-implementation.md text eol=lf",
  ]) {
    assert.ok(
      attributes.split(/\r?\n/).includes(rule),
      `reviewed artifact bytes require ${rule}`,
    );
  }
}

{
  const workflow = readFileSync(
    path.join(repoRoot, ".github/workflows/runtime-contract.yml"),
    "utf8",
  );
  assert.match(
    workflow,
    /- uses: actions\/checkout@v5\r?\n\s+with:\r?\n\s+fetch-depth: 0/,
    "runtime contract workflow must fetch the reviewed design commit",
  );
  for (const command of [
    "node scripts/test-validate-runtime-surface-contract.mjs",
    "node scripts/validate-runtime-surface-contract.mjs",
    "cargo test -p orca-tui runtime_surface_contract --lib --locked",
  ]) {
    assert.ok(workflow.includes(command), `runtime contract workflow must run ${command}`);
  }
}

assert.equal(typeof validator.parseRustEnum, "function", "the Rust enum parser is testable");
assert.deepEqual(
  validator.parseRustEnum(`
pub enum Fixture {
    #[serde(rename = "tuple,renamed")]
    Tuple(String, Vec<u8>), // line comment, with comma
    /* block comment containing FakeVariant, */
    /// doc comment, with comma
    Struct { value: Option<(u8, u8)> },
    #[cfg_attr(feature = "nested", serde(rename = "right]bracket"))]
    #[serde(rename = "right]bracket")]
    RightBracket,
    Final
}`, "pub enum Fixture {"),
  ["Tuple", "Struct", "RightBracket", "Final"],
  "Rust enum parsing handles attributes, comments, payloads, and a final variant without a comma",
);

assert.deepEqual(
  validator.parseRustEnum(String.raw`
pub enum LifetimeFixture<'a> {
    Existing,
    #[doc = "borrowed, static"]
    Hidden(&'static str),
    Named { value: &'a str },
    Character(char),
    Plain = 'x' as isize,
    Newline = '\n' as isize,
    Backslash = '\\' as isize,
    Quote = '\'' as isize,
    Unicode = '界' as isize,
}`, "pub enum LifetimeFixture<'a> {"),
  [
    "Existing",
    "Hidden",
    "Named",
    "Character",
    "Plain",
    "Newline",
    "Backslash",
    "Quote",
    "Unicode",
  ],
  "Rust enum parsing distinguishes lifetimes from character literals",
);

assert.doesNotThrow(
  () => validateNoLegacyInteractionSymbols({ repoRoot }),
  "the standalone legacy interaction deletion gate accepts the shim-free source tree",
);

assert.doesNotThrow(
  () => validateRuntimeSurfaceContract({ repoRoot, manifestPath, emitSuccess: false }),
  "the main runtime surface validator accepts the shim-free source tree",
);
console.log("runtime surface contract validator self-tests passed");
