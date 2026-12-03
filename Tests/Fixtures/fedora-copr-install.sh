#!/bin/bash
# Live RPM transaction in a disposable Fedora Docker job.
set -euo pipefail

[[ ${RUWAC_DISPOSABLE_FEDORA:-} == 1 && -f /.dockerenv && $(id -u) == 0 ]]
[[ $# == 4 || $# == 5 ]]
[[ $2 =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
fedora_release=${5:-44}
[[ $fedora_release == 44 || $fedora_release == 45 ]]
[[ ( $4 == upgrade && ( $3 == cli || $3 == desktop ) ) || ( $4 == install && $3 == cli ) ]]
grep -qx 'ID=fedora' /etc/os-release
grep -Fxq "VERSION_ID=$fedora_release" /etc/os-release
[[ $(uname -m) == x86_64 ]]
helper=$1
expected=$2
scope=$3
operation=$4
fixture_dir=$(cd "$(dirname "$0")" && pwd -P)
preserved_terminals=0
legacy=0.4.95
packages=(ruwac)
if [[ $scope == desktop ]]; then packages+=(ruwac-desktop); fi
legacy_rpms=()
for package in "${packages[@]}"; do
    legacy_rpms+=("$package-$legacy-1.fc$fedora_release")
done
scratch=$(mktemp -d)
stage=setup
daemon=

cleanup() {
    local rc=$?
    if [[ -n $daemon ]]; then
        fixture_cli rpc daemon.stop >/dev/null 2>&1 || kill "$daemon" 2>/dev/null || true
        wait "$daemon" 2>/dev/null || true
    fi
    if (( rc != 0 )); then printf 'Fedora COPR rehearsal failed during %s.\n' "$stage" >&2; fi
    rm -rf -- "$scratch"
}
trap cleanup EXIT

# Keep stdout as the machine-readable receipt. Fedora package checks retain GPG verification.
dnf -y install dnf5-plugins sudo shadow-utils util-linux python3 >&2
# Retain the RPMs fetched by the real transaction in this disposable container.
dnf config-manager setopt keepcache=1 >&2
useradd --create-home fixture
printf 'fixture ALL=(root) NOPASSWD: /usr/bin/dnf\n' > /etc/sudoers.d/ruwac-fixture
chmod 0440 /etc/sudoers.d/ruwac-fixture
visudo -c -f /etc/sudoers.d/ruwac-fixture >&2
chown fixture "$scratch"
socket="$scratch/control.sock"
fixture_cli() {
    runuser -u fixture -- env XDG_RUNTIME_DIR="$scratch" RUWAC_STATE_FILE="$scratch/state.json" \
        /usr/bin/ruwac --socket "$socket" "$@"
}
rpm_identity_format='%{VERSION} %{RELEASE} %{ARCH} %{SHA256HEADER}\n'
require_installed_scope() {
    local version=$1 package identity rpm_version rpm_release rpm_arch header_sha
    for package in "${packages[@]}"; do
        identity=$(rpm -q --qf "$rpm_identity_format" "$package") || return 1
        [[ $identity != *$'\n'* ]] || return 1
        read -r rpm_version rpm_release rpm_arch header_sha <<< "$identity"
        [[ $rpm_version == "$version" && $rpm_release == *".fc$fedora_release" &&
           $rpm_arch == x86_64 && $header_sha =~ ^[0-9a-f]{64}$ ]] || return 1
    done
    if [[ $scope == cli ]]; then
        ! rpm -q ruwac-desktop >/dev/null 2>&1
    fi
}

require_repo_signatures() {
    python3 - "$1" <<'PYTHON'
import configparser
from pathlib import Path
import sys
repo = "copr:copr.fedorainfracloud.org:zvegelj:" + sys.argv[1]
config = configparser.ConfigParser(interpolation=None)
config.read(sorted(Path("/etc/yum.repos.d").glob("*.repo")))
if not config.getboolean(repo, "gpgcheck", fallback=False):
    raise SystemExit("Expected COPR package GPG checks to be enabled.")
PYTHON
}

protect_dnf_state() {
    test -f /usr/lib/sysimage/libdnf5/packages.toml
    chmod 0600 /usr/lib/sysimage/libdnf5/packages.toml
    ! runuser -u fixture -- test -r /usr/lib/sysimage/libdnf5/packages.toml
}

start_daemon() {
    stage=daemon-startup
    fixture_cli serve >"$scratch/daemon.log" 2>&1 &
    daemon=$!
    for _ in {1..100}; do
        if fixture_cli health --json > "$scratch/health.json" 2>/dev/null && [[ -S $socket ]]; then
            return
        fi
        sleep 0.1
    done
    return 1
}

daemon_pid() {
    python3 -c 'import json,sys; print(json.load(sys.stdin)["result"]["pid"])'
}

if [[ $operation == upgrade ]]; then
    stage=legacy-install
    dnf -y copr enable zvegelj/ruwac >&2
    require_repo_signatures ruwac
    dnf -y install "${legacy_rpms[@]}" >&2
    require_installed_scope "$legacy"
    start_daemon
    before_pid=$(daemon_pid < "$scratch/health.json")
    [[ $before_pid =~ ^[1-9][0-9]*$ ]]
    socket_before=$(stat -c '%d:%i' "$socket")
    stage=terminal-startup
    runuser -u fixture -- python3 -B "$fixture_dir/fedora-copr-terminals.py" record "$scratch"
    stage=protected-state
    protect_dnf_state
else
    stage=verify-clean-container
    if rpm -q ruwac >/dev/null 2>&1 || rpm -q ruwac-desktop >/dev/null 2>&1; then
        exit 1
    fi
    [[ ! -e /usr/share/ruwac/rpm-installation.json ]]
    enabled=$(dnf -q repolist --enabled)
    [[ $enabled != *'copr:copr.fedorainfracloud.org:zvegelj:'* ]]
fi
stage=$operation
runuser -u fixture -- /bin/bash "$helper" ruwac unused-bootstrap >&2
require_installed_scope "$expected"
require_repo_signatures apps
grep -qsF '"kind":"distribution"' /usr/share/ruwac/rpm-installation.json
if [[ $operation == upgrade ]]; then
    after_pid=$(fixture_cli health --json | daemon_pid)
    [[ $before_pid == "$after_pid" && $socket_before == "$(stat -c '%d:%i' "$socket")" ]]
    stage=terminal-continuity
    preserved_terminals=$(runuser -u fixture -- python3 -B "$fixture_dir/fedora-copr-terminals.py" verify "$scratch")
    [[ $preserved_terminals == 5 ]]
else
    start_daemon
    [[ $(daemon_pid < "$scratch/health.json") =~ ^[1-9][0-9]*$ ]]
fi
stage=protected-current-query
protect_dnf_state
current=$(runuser -u fixture -- /bin/bash "$helper" ruwac unused-bootstrap)
[[ $current == *'Checking the Fedora COPR package update as administrator'* ]]
[[ $current == *'COPR package is current.'* ]]
stage=signature-check
rpm_evidence=()
for package in "${packages[@]}"; do
    signature=$(rpm -q --qf '%{RSAHEADER:pgpsig}\n' "$package")
    [[ $signature == *'Key ID '* ]]
    installed=$(rpm -q --qf "$rpm_identity_format" "$package")
    read -r rpm_version rpm_release rpm_arch header_sha <<< "$installed"
    filename="$package-$rpm_version-$rpm_release.$rpm_arch.rpm"
    mapfile -d '' -t cached < <(find /var/cache/libdnf5 -type f -path "*/packages/$filename" -print0)
    [[ ${#cached[@]} == 1 ]]
    [[ $(rpm -qp --qf "$rpm_identity_format" "${cached[0]}") == "$installed" ]]
    rpm --checksig "${cached[0]}" >&2
    rpm_sha=$(sha256sum "${cached[0]}")
    rpm_evidence+=("$package" "$rpm_version" "$rpm_release" "$rpm_arch" "$header_sha" "${rpm_sha%% *}")
done
stage=receipt
dnf_version=$(dnf --version)
python3 - "$fedora_release" "$legacy" "$expected" "${dnf_version%%$'\n'*}" "$scope" "$operation" "$preserved_terminals" "${rpm_evidence[@]}" <<'PYTHON'
import json
import sys
fedora_release, legacy, after, dnf, scope, operation, terminal_count, *rpm_fields = sys.argv[1:]
keys = ("name", "version", "release", "arch", "header_sha256", "rpm_sha256")
identities = [dict(zip(keys, rpm_fields[offset:offset + len(keys)], strict=True))
              for offset in range(0, len(rpm_fields), len(keys))]
result = {
    "status": "passed", "distribution": f"fedora-{fedora_release}-x86_64", "operation": operation,
    "fedora_version_id": fedora_release,
    "dnf": dnf, "before": legacy if operation == "upgrade" else None, "after": after,
    "scope": scope, "packages": [rpm["name"] for rpm in identities],
    "rpm_artifacts": identities,
    "protected_package_state_and_elevated_query": True,
    "gpg_checks_enabled_and_installed_rpm_has_signature_header": True,
}
if operation == "upgrade":
    result["original_daemon_and_socket_preserved"] = True
    result["original_terminal_processes_preserved"] = int(terminal_count)
    result["original_terminal_receivers_match_exact_bytes"] = True
else:
    result["started_with_no_ruwac_packages_or_repo"] = True
    result["installed_cli_started_daemon"] = True
print(json.dumps(result))
PYTHON
