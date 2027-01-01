#!/bin/bash
set -e

echo ">>> dsync Installer <<<"

# Version is extracted from the installed binary
if [ "$1" == "--version" ]; then
    VERSION=$(/usr/local/bin/dsync --version 2>/dev/null | grep -oP '\d+\.\d+\.\d+' || echo "not installed")
    echo "dsync v$VERSION"
    exit 0
fi

if [ "$EUID" -ne 0 ]; then
  echo "Error: Please run as root (sudo ./install.sh)"
  exit 1
fi

# 1. Install System Dependencies
echo ">>> Installing system dependencies..."
apt-get update
# util-linux provides hwclock
apt-get install -y build-essential curl util-linux

# 2. Try to Download Binary (x86_64 only)
ARCH=$(uname -m)
SKIP_BUILD=false

if [ "$ARCH" == "x86_64" ]; then
    echo ">>> Detected x86_64 architecture. Fetching latest release..."

    # Get release version from GitHub API
    RELEASE_VERSION=$(curl -sL https://api.github.com/repos/zbynekdrlik/dsync/releases/latest | grep -oP '"tag_name":\s*"\K[^"]+' || echo "latest")
    echo ">>> Installing Version: $RELEASE_VERSION"

    DOWNLOAD_URL="https://github.com/zbynekdrlik/dsync/releases/latest/download/dsync-linux-amd64"

    if curl --fail -L -o dsync_bin "$DOWNLOAD_URL"; then
        echo ">>> Download successful."

        echo ">>> Stopping existing service..."
        systemctl stop dsync 2>/dev/null || true

        echo ">>> Installing binary to /usr/local/bin/..."
        chmod +x dsync_bin
        mv dsync_bin /usr/local/bin/dsync
        SKIP_BUILD=true
    else
        echo ">>> Download failed. Falling back to source build."
    fi
else
    echo ">>> Architecture $ARCH detected. Building from source required."
fi

# 3. Build Release Binary (If download skipped or failed)
if [ "$SKIP_BUILD" = false ]; then
    # Install Rust
    if ! command -v cargo &> /dev/null; then
        echo ">>> Installing Rust..."
        curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
        source "$HOME/.cargo/env" || source "/root/.cargo/env"
    fi

    echo ">>> Building dsync from source..."
    export PATH="$HOME/.cargo/bin:/root/.cargo/bin:$PATH"

    if [ ! -f "Cargo.toml" ]; then
        echo ">>> Cargo.toml not found. Cloning repository to build..."
        cd $(mktemp -d)
        git clone https://github.com/zbynekdrlik/dsync.git .
    fi

    cargo build --release

    echo ">>> Stopping existing service..."
    systemctl stop dsync 2>/dev/null || true

    echo ">>> Installing binary to /usr/local/bin/..."
    cp target/release/dsync /usr/local/bin/
    chmod +x /usr/local/bin/dsync
fi

# 4. State Dir (dsync#147): the daemon uses /etc/dsync, else a pre-1.25 /etc/dantesync IN PLACE.
# Create /etc/dsync only when neither exists: a new empty dir would hide the legacy config.
if [ -d /etc/dsync ]; then
    echo ">>> State directory: /etc/dsync"
elif [ -d /etc/dantesync ]; then
    echo ">>> State directory: /etc/dantesync (pre-1.25, used in place; rename it to /etc/dsync to switch)"
else
    echo ">>> Creating state directory /etc/dsync..."
    mkdir -p /etc/dsync
fi

# 4b. Remove the pre-1.25 service and binary (dsync#147): one daemon per box.
if [ -f /etc/systemd/system/dantesync.service ]; then
    echo ">>> Removing the pre-1.25 dantesync.service..."
    systemctl stop dantesync 2>/dev/null || true
    systemctl disable dantesync 2>/dev/null || true
    rm -f /etc/systemd/system/dantesync.service
fi
rm -f /usr/local/bin/dantesync

# 5. Disable Conflicting Services
echo ">>> Disabling conflicting time services..."
systemctl stop systemd-timesyncd 2>/dev/null || true
systemctl disable systemd-timesyncd 2>/dev/null || true
systemctl stop chrony 2>/dev/null || true
systemctl disable chrony 2>/dev/null || true
systemctl stop ntp 2>/dev/null || true
systemctl disable ntp 2>/dev/null || true
# Additional PTP/NTP services found on some systems
systemctl stop ptp4l phc2sys time-sync-coordinator 2>/dev/null || true
systemctl disable ptp4l phc2sys time-sync-coordinator 2>/dev/null || true
# Disable NTP via timedatectl
timedatectl set-ntp false 2>/dev/null || true

# 6. Create Systemd Service
echo ">>> Creating systemd service..."
# Extract version from installed binary for service description
BINARY_VERSION=$(/usr/local/bin/dsync --version 2>/dev/null | grep -oP '\d+\.\d+\.\d+' || echo "unknown")
cat <<EOF > /etc/systemd/system/dsync.service
[Unit]
Description=dsync PTP Time Sync Service v$BINARY_VERSION
# dsync#260: no network target here. dsync waits for its card itself; the system's own wait for the
# network can last two minutes (a name server that does not answer) and would hold the Dante clock.

[Service]
# dsync#164: READY=1 only once the boot date is placed (bounded at 30 s inside dsync), so a unit
# ordered After=dsync.service starts on a placed wall.
Type=notify
NotifyAccess=main
TimeoutStartSec=120
# dsync#241: only programs in this slice may send on the Dante leg (the leg filter of dstack).
Slice=dleg.slice
# Run as root for port 319, adjtimex, and RTC ioctl access
User=root
Group=root
ExecStart=/usr/local/bin/dsync
Restart=always
RestartSec=5
# High priority for timestamping accuracy
CPUSchedulingPolicy=fifo
CPUSchedulingPriority=50

[Install]
WantedBy=multi-user.target
EOF

# 7. Enable and Start Service
echo ">>> Starting service..."
systemctl daemon-reload
systemctl enable dsync
systemctl restart dsync

# 8. Final Verification
echo ">>> Verifying installation..."
INSTALLED_VERSION=$(/usr/local/bin/dsync --version)
echo ">>> Installed: $INSTALLED_VERSION"

echo ">>> Installation Complete!"
echo ">>> Check status with: systemctl status dsync"
echo ">>> View logs with: journalctl -u dsync -f"
