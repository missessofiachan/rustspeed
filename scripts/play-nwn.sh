#!/usr/bin/env bash
set -euo pipefail

NWN_DIR="/var/mnt/nvme-game-2/SteamLibrary/steamapps/common/Neverwinter Nights/bin/linux-x86"
RUSTSPEED_LAUNCH="/var/home/sofia/Desktop/usr/rustspeed/target/release/rustspeed-launch"

cd "$NWN_DIR"
export RUSTSPEED_FORCE_HOOK=1
export SteamAppId=704450

exec mangohud "$RUSTSPEED_LAUNCH" ./nwmain-linux "$@"
