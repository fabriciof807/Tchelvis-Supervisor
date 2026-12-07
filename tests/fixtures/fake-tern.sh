#!/usr/bin/env bash
set -euo pipefail

STATE_DIR="${FAKE_TERN_DIR:-/tmp/fake-tern-state}"

if [[ "${1:-}" == "--state-dir" ]]; then
  STATE_DIR="${2:?missing --state-dir value}"
  shift 2
fi

if [[ "${1:-}" == "tern" ]]; then
  shift
fi

mkdir -p "$STATE_DIR/blocks"
COUNTER_FILE="$STATE_DIR/next_id"

cmd="${1:-}"
if [[ -z "$cmd" ]]; then
  echo "missing subcommand" >&2
  exit 2
fi
shift

case "$cmd" in
  --version)
    echo "tern 0.9.44"
    ;;
  ls)
    if [[ "${1:-}" != "--json" ]]; then
      echo "expected --json" >&2
      exit 2
    fi
    printf '{"sessions":[{"id":1,"name":"main","tabs":[{"id":10,"blocks":['
    first=1
    shopt -s nullglob
    for meta in "$STATE_DIR"/blocks/*.meta; do
      IFS=$'\t' read -r bid btitle bcwd bprog bexited < "$meta"
      if [[ $first -eq 0 ]]; then
        printf ','
      fi
      first=0
      esc_title=${btitle//\\/\\\\}
      esc_title=${esc_title//\"/\\\"}
      esc_cwd=${bcwd//\\/\\\\}
      esc_cwd=${esc_cwd//\"/\\\"}
      esc_prog=${bprog//\\/\\\\}
      esc_prog=${esc_prog//\"/\\\"}
      printf '{"id":%s,"title":"%s","cwd":"%s","program":"%s","exited":%s,"live":true,"focused":false}' \
        "$bid" "$esc_title" "$esc_cwd" "$esc_prog" "$bexited"
    done
    printf ']}]}],"detached":[]}\n'
    ;;
  capture)
    id="${1:-}"
    meta="$STATE_DIR/blocks/$id.meta"
    log="$STATE_DIR/blocks/$id.log"
    if [[ ! -f "$meta" ]]; then
      echo "block not found: $id" >&2
      exit 1
    fi
    cat "$log"
    ;;
  send)
    id="${1:-}"
    kind="${2:-}"
    val="${3:-}"
    meta="$STATE_DIR/blocks/$id.meta"
    log="$STATE_DIR/blocks/$id.log"
    if [[ ! -f "$meta" ]]; then
      echo "block not found: $id" >&2
      exit 1
    fi
    case "$kind" in
      text)
        printf '%s' "$val" >> "$log"
        ;;
      keys)
        if [[ "$val" == "Enter" || "$val" == "Return" ]]; then
          printf '\n' >> "$log"
        fi
        ;;
      *)
        echo "unknown send kind: $kind" >&2
        exit 2
        ;;
    esac
    ;;
  new)
    sub="${1:-}"
    if [[ "$sub" != "tab" ]]; then
      echo "expected 'tab' subcommand" >&2
      exit 2
    fi
    shift
    cwd=""
    keep_open=0
    json=0
    while [[ $# -gt 0 ]]; do
      case "$1" in
        --json)
          json=1
          shift
          ;;
        --keep-open)
          keep_open=1
          shift
          ;;
        --cwd)
          cwd="${2:-}"
          shift 2
          ;;
        --)
          shift
          break
          ;;
        *)
          shift
          ;;
      esac
    done
    if [[ $json -ne 1 || $keep_open -ne 1 ]]; then
      echo "expected --json and --keep-open" >&2
      exit 2
    fi
    next=25769803800
    if [[ -f "$COUNTER_FILE" ]]; then
      next=$(( $(cat "$COUNTER_FILE") + 1 ))
    fi
    echo "$next" > "$COUNTER_FILE"
    id="$next"
    prog="${1:-sh}"
    printf '%s\t%s\t%s\t%s\tfalse\n' "$id" "$prog" "$cwd" "$prog" > "$STATE_DIR/blocks/$id.meta"
    : > "$STATE_DIR/blocks/$id.log"
    if [[ $# -gt 0 ]]; then
      printf 'spawned: %s\n' "$*" >> "$STATE_DIR/blocks/$id.log"
    fi
    printf '{"session_id":1,"tab_id":10,"block_id":%s}\n' "$id"
    ;;
  close)
    id="${1:-}"
    meta="$STATE_DIR/blocks/$id.meta"
    log="$STATE_DIR/blocks/$id.log"
    if [[ ! -f "$meta" ]]; then
      echo "block not found: $id" >&2
      exit 1
    fi
    rm -f "$meta" "$log"
    ;;
  *)
    echo "unknown subcommand: $cmd" >&2
    exit 2
    ;;
esac
