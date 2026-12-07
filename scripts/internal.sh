# Load one value from the gitignored config.yaml next to this repo.
# Usage from a script in the repo root: source scripts/internal.sh && internal_get gcp.project_id

_internal_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CONFIG_YAML="${CONFIG_YAML:-${_internal_root}/config.yaml}"

internal_get() {
  if [[ ! -f "${CONFIG_YAML}" ]]; then
    echo "ERROR: ${CONFIG_YAML} is missing. See ${_internal_root}/README.md for how to create it." >&2
    exit 1
  fi
  python3 "${_internal_root}/scripts/yaml_get.py" "${CONFIG_YAML}" "$1"
}

# NAME_SET=1 when the shell or config.yaml supplies the key, including an
# explicit empty value. A missing key leaves the built-in default in place.
load_setting() {
  local var_name="$1"
  local yaml_key="$2"
  local set_name="${var_name}_SET"
  if [[ -n "${!var_name+x}" ]]; then
    printf -v "${set_name}" '%s' 1
    return
  fi
  if [[ ! -f "${CONFIG_YAML}" ]]; then
    echo "ERROR: ${CONFIG_YAML} is missing. See ${_internal_root}/README.md for how to create it." >&2
    exit 1
  fi
  local value status
  set +e
  value="$(python3 "${_internal_root}/scripts/yaml_get.py" --optional "${CONFIG_YAML}" "${yaml_key}")"
  status=$?
  set -e
  if [[ "${status}" -eq 2 ]]; then
    printf -v "${var_name}" '%s' ""
    printf -v "${set_name}" '%s' 0
    return
  fi
  if [[ "${status}" -ne 0 ]]; then
    exit "${status}"
  fi
  printf -v "${var_name}" '%s' "${value}"
  printf -v "${set_name}" '%s' 1
}

load_egress_settings() {
  load_setting EGRESS_TARGETS egress.targets
  load_setting EGRESS_READY egress.ready
}

run_deploy() {
  local updates=()
  if [[ "${EGRESS_TARGETS_SET:-0}" -eq 1 ]]; then
    updates+=("EGRESS_TARGETS=${EGRESS_TARGETS:-}")
  fi
  if [[ "${EGRESS_READY_SET:-0}" -eq 1 ]]; then
    updates+=("EGRESS_READY=${EGRESS_READY:-}")
  fi
  if [[ "${#updates[@]}" -gt 0 ]]; then
    local joined
    joined="$(IFS='|'; echo "${updates[*]}")"
    gcloud run deploy "$@" --update-env-vars "^|^${joined}"
  else
    gcloud run deploy "$@"
  fi
}
