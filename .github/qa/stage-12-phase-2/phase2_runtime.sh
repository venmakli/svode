#!/usr/bin/env bash
# Run only on a GitHub-hosted x86_64 Linux QA runner or a disposable equivalent.
set -Eeuo pipefail

if [[ $# -ne 4 || ! "$1" =~ ^(systemd|container)$ ]]; then
  echo "Usage: $0 systemd|container APP_CHECKOUT ARCHIVE EXPECTED_SHA256" >&2
  exit 2
fi
mode=$1
checkout=$(realpath "$2")
archive=$(realpath "$3")
digest=$4
test -f "$archive"
if [[ ! "$digest" =~ ^[0-9a-fA-F]{64}$ ]]; then
  echo "Expected the SHA-256 recorded by the archive build" >&2
  exit 2
fi
if [[ $(uname -s) != Linux || $(uname -m) != x86_64 ]]; then
  echo "Fixture requires a native Linux x86_64 host. Run it in GitHub Actions." >&2
  exit 77
fi
if [[ "${GITHUB_ACTIONS:-false}" != true && "${SVODE_DISPOSABLE_CI_VM:-false}" != true ]]; then
  echo "Run only on the GitHub runner or explicitly set SVODE_DISPOSABLE_CI_VM=true for a disposable QA VM." >&2
  exit 77
fi

scripts=$(dirname "$(realpath "$0")")
staging=$(mktemp -d /tmp/svode-p2.XXXXXX)
user=""
container=""
image=""
uid=""
cleanup() {
  local rc=$?
  set +e
  if [[ $rc -ne 0 ]]; then
    if [[ -n "$uid" ]]; then
      sudo journalctl -u "user@$uid.service" --no-pager -n 30
      sudo journalctl "_UID=$uid" --no-pager -n 60
    fi
    if [[ -n "$container" ]]; then
      docker logs "$container" 2>/dev/null
    fi
  fi
  if [[ -n "$user" && -n "$uid" ]]; then
    sudo loginctl disable-linger "$user"
    sudo loginctl terminate-user "$user"
    sudo userdel -r "$user"
  fi
  if [[ -n "$container" ]]; then
    docker rm -f "$container" >/dev/null 2>&1
  fi
  if [[ -n "$image" ]]; then
    docker image rm "$image" >/dev/null 2>&1
  fi
  rm -rf "$staging"
  exit "$rc"
}
trap cleanup EXIT

# The archive's expected digest comes from the build stage. Do not derive it
# from the copied bytes when checking the delivery adapter.
chmod 0755 "$staging"
install -m 0644 "$archive" "$staging/standalone.tar.gz"
install -m 0644 "$checkout/scripts/install.sh" "$staging/install.sh"
install -m 0644 "$checkout/crates/svode-remote-agent/tests/fixtures/agent.py" "$staging/agent.py"
install -m 0644 "$scripts/phase2_runtime.py" "$staging/phase2_runtime.py"

if [[ "$mode" == systemd ]]; then
  if [[ $(cat /proc/1/comm) != systemd ]]; then
    echo "The runner lacks a real systemd init" >&2
    exit 77
  fi
  user="svodep2${BASHPID}"
  if getent passwd "$user" >/dev/null; then
    echo "Disposable account already exists: $user" >&2
    exit 1
  fi
  sudo useradd --create-home --shell /bin/bash "$user"
  uid=$(id -u "$user")
  home=$(getent passwd "$user" | cut -d: -f6)
  sudo loginctl enable-linger "$user"

  as_fixture() {
    sudo -u "$user" env -i \
      "HOME=$home" "USER=$user" "LOGNAME=$user" SHELL=/bin/bash \
      PATH=/usr/local/bin:/usr/bin:/bin LANG=C.UTF-8 \
      "XDG_RUNTIME_DIR=/run/user/$uid" "DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$uid/bus" \
      "XDG_CONFIG_HOME=$home/.config" "XDG_DATA_HOME=$home/.local/share" \
      SVODE_PRODUCT_IDENTIFIER=svode-phase2-qa \
      /bin/bash -c 'cd "$HOME" && exec "$@"' fixture "$@"
  }
  for _ in {1..30}; do
    if as_fixture systemctl --user show-environment >/dev/null 2>&1; then
      break
    fi
    sleep 1
  done
  if ! as_fixture systemctl --user show-environment >/dev/null; then
    echo "The disposable user manager is unavailable; on Ubuntu install dbus-user-session before the probe" >&2
    exit 77
  fi

  # On a hosted runner a new user manager may inherit another account's
  # D-Bus address. Check from a real user unit before testing svode's unit.
  service_can_reach_manager() {
    as_fixture systemd-run --user --quiet --wait --pipe \
      /usr/bin/systemctl --user show-environment >/dev/null
  }
  if ! service_can_reach_manager; then
    echo "User manager environment before fixture correction:"
    as_fixture systemctl --user show-environment | grep -E '^(XDG_RUNTIME_DIR|DBUS_SESSION_BUS_ADDRESS)=' || true
    as_fixture systemctl --user set-environment \
      "XDG_RUNTIME_DIR=/run/user/$uid" "DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$uid/bus"
    service_can_reach_manager
    echo "Disposable user unit can reach its own systemd manager"
  fi

  as_fixture /usr/bin/python3 "$staging/phase2_runtime.py" "$mode" \
    "$staging/install.sh" "$staging/standalone.tar.gz" "$digest" "$staging/agent.py"
else
  docker info --format '{{.OSType}}/{{.Architecture}}'
  image="svode-phase2-fixture:$BASHPID"
  container="svode-phase2-fixture-$BASHPID"
  # Empty build context, no credentials or checkout available during image creation.
  mkdir "$staging/image"
  docker build --platform linux/amd64 --tag "$image" -f - "$staging/image" <<'DOCKER'
FROM ubuntu:22.04
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates git python3 && rm -rf /var/lib/apt/lists/*
RUN useradd --create-home --uid 10001 --shell /bin/bash fixture && \
    python3 -c 'import uuid; from pathlib import Path; Path("/etc/machine-id").write_text(uuid.uuid4().hex + "\n")'
USER fixture
WORKDIR /home/fixture
ENV HOME=/home/fixture USER=fixture LOGNAME=fixture SHELL=/bin/bash LANG=C.UTF-8
ENV XDG_CONFIG_HOME=/home/fixture/.config XDG_DATA_HOME=/home/fixture/.local/share
ENV SVODE_PRODUCT_IDENTIFIER=svode-phase2-qa
DOCKER
  # Sleep is PID 1. Container restart preserves the writable fixture HOME.
  docker run --detach --name "$container" --platform linux/amd64 --network none \
    --mount "type=bind,src=$staging,dst=/qa,readonly" "$image" /usr/bin/sleep infinity
  docker exec "$container" /usr/bin/python3 /qa/phase2_runtime.py container \
    /qa/install.sh /qa/standalone.tar.gz "$digest" /qa/agent.py
  docker restart --time 0 "$container"
  docker exec "$container" /usr/bin/python3 /qa/phase2_runtime.py --after-container-restart container \
    /qa/install.sh /qa/standalone.tar.gz "$digest" /qa/agent.py
fi
