#!/usr/bin/env bash
set -euo pipefail

# HuggingFace curl wrapper with retry/backoff and error surfacing.
# Honors:
#   HF_TOKEN            - bearer token if set
#   HF_REQUEST_DELAY    - base delay in seconds (default 1)
#   HF_MAX_RETRIES      - max retries on 429/5xx (default 5)
#   HF_BACKOFF_FACTOR   - exponential backoff multiplier (default 2)
# Passes all args to curl. Handles both body mode (default) and
# write-out mode (-w "%{http_code}") used for existence checks.
max_retries="${HF_MAX_RETRIES:-5}"
base_delay="${HF_REQUEST_DELAY:-1}"
backoff_factor="${HF_BACKOFF_FACTOR:-2}"

has_write_out=false
for arg in "$@"; do
    case "$arg" in
        -w|--write-out|-w*|--write-out=*|-o|--output|-o*|--output=*)
            has_write_out=true
            ;;
    esac
done

auth_args=()
if [ "${HF_TOKEN+set}" = set ]; then
    auth_args=(-H "Authorization: Bearer $HF_TOKEN")
fi

# Write-out mode: caller expects HTTP code on stdout (e.g. -o /dev/null -w "%{http_code}")
if [ "$has_write_out" = true ]; then
    attempt=0
    while true; do
        output=$(curl -s "${auth_args[@]}" "$@" 2>&1 || true)
        if [[ "$output" =~ ^[0-9]{3}$ ]]; then
            if [[ "$output" == "429" || "$output" =~ ^5[0-9]{2}$ ]]; then
                if [ "$attempt" -lt "$max_retries" ]; then
                    delay=$(awk "BEGIN {print $base_delay * ($backoff_factor ^ $attempt)}")
                    echo "WARN: HF API $output for $* (attempt $((attempt+1))/$((max_retries+1))), retrying in ${delay}s" >&2
                    sleep "$delay"
                    attempt=$((attempt+1))
                    continue
                fi
            fi
        fi
        echo "$output"
        exit 0
    done
fi

# Body mode: fetch body + HTTP code, retry on 429/5xx, surface errors
attempt=0
while true; do
    tmp_body=$(mktemp)
    http_code=$(curl -s -o "$tmp_body" -w "%{http_code}" "${auth_args[@]}" "$@" 2>/dev/null || echo "000")
    if [[ "$http_code" =~ ^2[0-9]{2}$ ]]; then
        cat "$tmp_body"
        rm -f "$tmp_body"
        exit 0
    fi
    if [[ "$http_code" == "404" ]]; then
        cat "$tmp_body"
        rm -f "$tmp_body"
        exit 0
    fi
    if [[ "$http_code" == "429" || "$http_code" =~ ^5[0-9]{2}$ || "$http_code" == "000" ]]; then
        if [ "$attempt" -lt "$max_retries" ]; then
            body_preview=$(head -c 500 "$tmp_body" 2>/dev/null || true)
            delay=$(awk "BEGIN {print $base_delay * ($backoff_factor ^ $attempt)}")
            echo "WARN: HF API $http_code for $* (attempt $((attempt+1))/$((max_retries+1))), retrying in ${delay}s): $body_preview" >&2
            rm -f "$tmp_body"
            sleep "$delay"
            attempt=$((attempt+1))
            continue
        fi
    fi
    echo "ERROR: HF API request failed with HTTP $http_code for $*: $(cat "$tmp_body" | head -c 1000)" >&2
    cat "$tmp_body"
    rm -f "$tmp_body"
    if [[ "$http_code" =~ ^4[0-9]{2}$ ]]; then
        exit 1
    fi
    exit 1
done
