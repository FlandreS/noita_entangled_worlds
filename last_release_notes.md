## Local's Entangled World v1.6.48

Makes the save slots from v1.6.47 safer:

- Resetting or deleting a slot and restoring backups now always keep a backup, even if automatic backups were set to 0.
- Opening the proxy twice can't mix up single-player and multiplayer worlds anymore.
- Copying large worlds doesn't freeze the window anymore, and checks for enough free disk space first.

New since v1.6.47: save slots that also cover single-player, and checkpoints to roll back to:

- **Save slots**:
  - Starting Noita from the proxy backs up all of your single-player worlds (`save00` to `save06`), loads the worlds of the selected slot, and puts your own worlds back afterwards. This needs "Protect single-player saves" to be enabled.
  - Automatic and named backups of slots and single-player worlds, in the new "Backups..." window.
  - Warns when the selected slot was last played with a different host.
  - Large worlds are copied in the background, after checking that there's enough free disk space.
  - The proxy can only be opened once, so that two of them can't swap the same saves. Additional ones are possible if "Don't use a predetermined port" is enabled, but leave saves alone.
- **Checkpoints**:
  - Made every 10 minutes while playing, at the same time for all players. The last hour of play is kept.
  - To roll back, everyone restores the checkpoint with the same time in "Backups...".
  - The crash backup now also contains orbs and fungal shifts.
- **Damaged worlds**: if the shared world can't be loaded, the proxy asks what to do instead of starting over with an empty world, and keeps the damaged files.
- Updates and the mod are now downloaded from `FlandreS/noita_entangled_worlds`. When coming from a version before v1.6.47, download this one manually once.

## Installation

Download and unpack `noita_proxy-win.zip` or `noita_proxy-linux.zip`, depending on your OS. After that, launch the proxy.

Proxy is able to download and install the mod automatically. There is no need to download the mod (`quant.ew.zip`) manually.

You'll be prompted for a path to `noita.exe` when launching the proxy for the first time.
It should be detected automatically as long as you use steam version of the game and steam is launched.

## Updating

There is a button in bottom-left corner on noita_proxy's main screen that allows to auto-update to a new version when one is available.
