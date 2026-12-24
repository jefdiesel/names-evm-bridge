#!/bin/bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# install-service.sh: one role's headless Logos Core daemon as a LaunchAgent (macOS) or a systemd user unit (Linux).
# The work is in install_service.py beside this file (stdlib Python 3.9 or later); its docstring has the usage.
#   install-service.sh [print|install|uninstall|status] ROLE_FILE [--yes] [--logs]
HERE=$(cd "$(dirname "$0")" && pwd)
if [ -x /usr/bin/python3 ]; then PY=/usr/bin/python3; else PY=$(command -v python3) || { echo "install-service: needs python3" >&2; exit 2; }; fi
exec "$PY" -I -B "$HERE/install_service.py" "$@"
