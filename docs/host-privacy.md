# Host device permissions

macOS asks for **AIM Runtime** access when Android uses the Mac's Bluetooth,
camera, microphone or location through `linux-run` (`dev.aim.linux-run`).
Allow the requested access for Android apps to use that device; Android's own
app permissions still apply.

Change a grant in **System Settings → Privacy & Security** under **Bluetooth**,
**Camera**, **Microphone** or **Location Services**, using the **AIM Runtime** entry.

macOS also asks for the **local network**, which apps need to reach devices at
home or in the office. Without it they get "No route to host" for every address
there; those past the router work.

- macOS keeps this grant by signing identifier and executable path, and applies
  it to the UUID of the build. The identifier is `dev.aim.linux-run` with and
  without [local signing](build.md#local-signing-for-macos-permissions), so a
  rebuild at the same path needs no new answer. A copy at another path does.
- The first connection of a new build still fails. macOS then reads the new
  UUID, and connections work within half a second.
- New builds stayed denied while local network prompts waited for an answer, and
  were allowed once all were answered (2026-12-24, macOS 27).
