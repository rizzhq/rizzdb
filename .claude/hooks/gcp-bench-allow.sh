#!/bin/bash
# PreToolUse hook (matcher mcp__.*__gcp_run_gcloud_command: the server prefix differs between
# sessions, e.g. a UUID instead of "Jakub"): approve gcloud MCP calls scoped to the NexDB measurement project only
# (docs/bench-gcp.md). Anything else -- another project, no --project, deletes, IAM or
# project-level commands -- falls through to the normal permission prompt.
input=$(cat)
cmd=$(jq -r '.tool_input.command // ""' <<<"$input")
quota=$(jq -r '.tool_input.project // ""' <<<"$input")
[ "$quota" = "projects/jsedlacek-agent-tools" ] || exit 0
[[ "$cmd" == gcloud\ * ]] || exit 0
# Exactly one --project, and it is the bench project.
[ "$(grep -o -- '--project=[^ ]*' <<<"$cmd" | sort -u)" = "--project=jsedlacek-nexdb-bench" ] || exit 0
# Cloud Storage paths only inside the results bucket.
if grep -oE 'gs://[^ ]*' <<<"$cmd" | grep -qvE '^gs://jsedlacek-nexdb-bench-results(/|$)'; then exit 0; fi
# Never auto-approve destructive or access-changing verbs, or project-level commands.
if grep -qE '(^| )(delete|remove-iam-policy-binding|set-iam-policy|add-iam-policy-binding|destroy|disable|rm)( |$)|^gcloud (projects|organizations|resource-manager) ' <<<"$cmd"; then
  exit 0
fi
jq -n '{hookSpecificOutput: {hookEventName: "PreToolUse", permissionDecision: "allow",
  permissionDecisionReason: "gcloud scoped to jsedlacek-nexdb-bench (.claude/hooks/gcp-bench-allow.sh)"}}'
