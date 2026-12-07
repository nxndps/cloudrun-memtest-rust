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
