#!/usr/bin/env bash
set -euo pipefail

STATE_DIR="${FAKE_MUX_DIR:-/tmp/fake-mux-state}"

if [[ "${1:-}" == "--state-dir" ]]; then
  STATE_DIR="${2:?missing --state-dir value}"
  shift 2
fi

mkdir -p "$STATE_DIR/panes"
COUNTER_FILE="$STATE_DIR/next_id"

cmd="${1:-}"
if [[ -z "$cmd" ]]; then
  echo "missing subcommand" >&2
  exit 2
fi
shift

case "$cmd" in
  probe)
    echo "fake-mux 1.0.0"
    ;;
  spawn)
    name=""
    cwd=""
    while [[ $# -gt 0 ]]; do
      case "$1" in
        --name)
          name="${2:-}"
          shift 2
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

    next=1
    if [[ -f "$COUNTER_FILE" ]]; then
      next=$(( $(cat "$COUNTER_FILE") + 1 ))
    fi
    echo "$next" > "$COUNTER_FILE"
    id="pane-$next"

    printf '%s\t%s\t%s\n' "$id" "$name" "$cwd" > "$STATE_DIR/panes/$id.meta"
    : > "$STATE_DIR/panes/$id.log"
    if [[ $# -gt 0 ]]; then
      printf 'spawned: %s\n' "$*" >> "$STATE_DIR/panes/$id.log"
    fi
    echo "$id"
    ;;
  list)
    printf '['
    first=1
    shopt -s nullglob
    for meta in "$STATE_DIR"/panes/*.meta; do
      IFS=$'\t' read -r pid pname pcwd < "$meta"
      if [[ $first -eq 0 ]]; then
        printf ','
      fi
      first=0
      esc_id=${pid//\\/\\\\}
      esc_id=${esc_id//\"/\\\"}
      esc_name=${pname//\\/\\\\}
      esc_name=${esc_name//\"/\\\"}
      esc_cwd=${pcwd//\\/\\\\}
      esc_cwd=${esc_cwd//\"/\\\"}
      printf '{"id":"%s","name":"%s","cwd":"%s"}' "$esc_id" "$esc_name" "$esc_cwd"
    done
    printf ']\n'
    ;;
  read)
    id="${1:-}"
    lines="${2:-50}"
    meta="$STATE_DIR/panes/$id.meta"
    log="$STATE_DIR/panes/$id.log"
    if [[ ! -f "$meta" ]]; then
      echo "pane not found: $id" >&2
      exit 1
    fi
    tail -n "$lines" "$log"
    ;;
  send)
    id="${1:-}"
    meta="$STATE_DIR/panes/$id.meta"
    log="$STATE_DIR/panes/$id.log"
    if [[ ! -f "$meta" ]]; then
      echo "pane not found: $id" >&2
      exit 1
    fi
    cat >> "$log"
    printf '\n' >> "$log"
    ;;
  close)
    id="${1:-}"
    meta="$STATE_DIR/panes/$id.meta"
    log="$STATE_DIR/panes/$id.log"
    if [[ ! -f "$meta" ]]; then
      echo "pane not found: $id" >&2
      exit 1
    fi
    rm -f "$meta" "$log"
    ;;
  *)
    echo "unknown subcommand: $cmd" >&2
    exit 2
    ;;
esac
