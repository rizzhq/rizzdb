#!/bin/bash
# PreToolUse hook (matcher mcp__.*__gcp_run_gcloud_command: the server prefix differs between
# sessions, e.g. a UUID instead of "Jakub"): approve gcloud MCP calls scoped to the RizzDB measurement project only
# (docs/bench-gcp.md). Anything else -- another project, no --project, deletes, IAM or
# project-level commands -- falls through to the normal permission prompt.
# The connector's own tool permission (claude.ai/customize/connectors) is set to "always allow";
# this hook narrows it again: in-scope calls are allowed, everything else is sent to the
# permission prompt ("ask").
ask() {
  jq -n --arg r "$1" '{hookSpecificOutput: {hookEventName: "PreToolUse", permissionDecision: "ask",
    permissionDecisionReason: ("outside the RizzDB bench scope: " + $r)}}'
  exit 0
}
input=$(cat)
cmd=$(jq -r '.tool_input.command // ""' <<<"$input")
quota=$(jq -r '.tool_input.project // ""' <<<"$input")
[ "$quota" = "projects/jsedlacek-agent-tools" ] || ask "quota project"
[[ "$cmd" == gcloud\ * ]] || ask "not a gcloud command"
# Exactly one --project, and it is the bench project.
[ "$(grep -o -- '--project=[^ ]*' <<<"$cmd" | sort -u)" = "--project=jsedlacek-nexdb-bench" ] || ask "--project"
# Cloud Storage paths only inside the results bucket.
if grep -oE 'gs://[^ ]*' <<<"$cmd" | grep -qvE '^gs://jsedlacek-nexdb-bench-results(/|$)'; then ask "bucket"; fi
# Never auto-approve destructive or access-changing verbs, or project-level commands.
if grep -qE '(^| )(delete|remove-iam-policy-binding|set-iam-policy|add-iam-policy-binding|destroy|disable|rm)( |$)|^gcloud (projects|organizations|resource-manager) ' <<<"$cmd"; then
  ask "destructive, IAM or project-level command"
fi
jq -n '{hookSpecificOutput: {hookEventName: "PreToolUse", permissionDecision: "allow",
  permissionDecisionReason: "gcloud scoped to jsedlacek-nexdb-bench (.claude/hooks/gcp-bench-allow.sh)"}}'
