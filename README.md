# chinwag

A lightweight, fully open-source terminal client for Discord, written in Rust.

chinwag doesn't wrap or modify Discord's own client. It talks to Discord's
gateway and HTTP API directly and draws everything itself with
[ratatui](https://ratatui.rs).

> [!WARNING]
> chinwag is an unofficial client. Third-party clients break Discord's Terms
> of Service, and accounts can be banned for using them. Use it at your own
> risk; a secondary account is a good idea, especially while chinwag is in alpha.

## Status

Alpha. What works:

- Logging in by scanning a QR code with the Discord mobile app, or by pasting
  a token. The token is stored in your system keyring (GNOME Keyring, KWallet
  or any other Secret Service provider).
- Servers, channels (hidden according to your permissions) and DMs, in
  Discord's sidebar order.
- Reading messages: history loads as you scroll; new, edited and deleted
  messages appear live.
- Sending, replying, editing and deleting messages. Typing indicators both ways.
- Unread and mention markers; channels are marked read as you view them; muted
  channels and servers are respected.
- Basic markdown: bold, italic, underline, strikethrough, spoilers, inline code,
  code blocks, quotes and headings. Mentions, channel links, custom emoji and
  timestamps are rendered as names.
- Attachments and embeds as text; `o` opens a message's link or attachment in
  your browser.
- Automatic reconnect and session resume.
- **Screen sharing (Go Live, new, alpha):** press `S` in a voice channel,
  choose what viewers should hear (nothing, all desktop audio, or one app),
  pick a screen or window in your desktop's sharing dialog, and you're live.
  `P` pauses, `S` stops. Sound is captured through PipeWire; "all desktop
  audio" leaves out the voice call itself, so nobody hears it twice. Video is H.264 (encoded on the CPU with OpenH264)
  and end-to-end encrypted with DAVE. Default quality is 720p30 (Discord's
  limit without Nitro); choose more in the settings.
- **Watching streams (new, alpha):** people who are live show `LIVE` under
  the voice channel. Select one and press Enter to watch their stream in a
  separate window, inside chinwag, or both (setting "Watch streams in"; `V`
  shows or hides it inside chinwag). Inside chinwag the picture uses the
  kitty graphics protocol (kitty, Ghostty, WezTerm, Konsole…) or coloured
  half-block characters in any other terminal. `W` (or closing the window) stops.
  H.264 and VP8 streams work (VP8 needs libvpx, which most desktops have);
  AV1 and VP9 streams don't yet. The stream's sound
  plays through your call audio.
- **Quick switcher (Ctrl+K):** jump to any channel, DM or server by typing
  part of its name. Start with `@`, `#` or `*` to search only DMs,
  channels or servers.
- **Desktop notifications** for DMs and mentions (respecting your mutes),
  except for the channel you're looking at. They can be turned off, or set to
  hide the message text, in the settings.
- **Voice channels (new, alpha):** join with Enter, see who's connected and
  who's talking, mute (`m`), deafen (`D`) and leave (`X`). Audio is
  end-to-end encrypted with Discord's DAVE protocol. You transmit when your
  mic picks up speech (voice activity); headphones avoid echo.
- **Settings (`,`):** mic sensitivity with a live level meter, microphone
  and speakers, joining voice muted, stream quality and notifications. See
  [Settings](#settings).

Not yet: AV1/VP9 streams, DM calls, camera,
captcha prompts, threads and forum channels, member list,
reactions, image previews, server folders.

## Install

Each [release](https://github.com/itamarno1/chinwag/releases) has two
downloads for x86_64 Linux (glibc 2.39 or newer: Arch, Fedora 40+, Ubuntu
24.04+ and similar):

- **AppImage:** `chmod +x chinwag-*.AppImage` and run it in a terminal.
  It brings its own Opus; PipeWire and ALSA come from your system.
- **`.tar.xz`:** extract it and run `./chinwag`, or put `chinwag` somewhere
  in your `PATH` (e.g. `~/.local/bin`). It uses the system's `libopus`,
  ALSA (`libasound`) and `libpipewire`.

On Arch, `packaging/arch/PKGBUILD` installs the release as a package:
`makepkg -si` in that folder.

libvpx is optional (watching VP8 streams), as is xdg-desktop-portal
(screen sharing).

Or build it yourself (Rust 1.89 or newer, plus the `libopus`, `alsa-lib` and
`pipewire` development packages and `clang`):

```sh
git clone https://github.com/itamarno1/chinwag
cd chinwag
cargo build --release
./target/release/chinwag
```

## Logging in

On first start chinwag shows a QR code. In the Discord mobile app, open
Settings, tap **Scan QR Code**, scan it and confirm. chinwag gets its own
login session, just like the desktop app does.

If the code doesn't fit, make the terminal at least about 80×21.
`chinwag --login` shows the login screen again, for example to switch
accounts, and `chinwag --logout` removes the saved token.

### Logging in with a token instead

Press `t` on the login screen and paste a token. One way to find yours:

1. Open <https://discord.com/app> in your browser and log in.
2. Open the developer tools (F12), go to the **Network** tab and reload.
3. Click any request to `discord.com/api/...` and copy the value of the
   `Authorization` request header.

Treat the token like your password: anyone who has it can use your account.
Logging out of Discord everywhere or changing your password invalidates it.
If you have no keyring, set `CHINWAG_TOKEN` in the environment instead (it is
then not saved anywhere).

## Keys

| Key | Action |
| --- | --- |
| `Ctrl+K` | Quick switcher |
| `Tab` / `Shift+Tab` | Next / previous pane |
| `h` `j` `k` `l`, arrows | Move; `h`/`l` switch panes |
| `Enter` | Open server or channel; send message |
| `i` | Start typing |
| `Esc` | Stop typing, cancel reply/edit, deselect |
| `g` / `G` | Top / bottom |
| `PgUp` `PgDn`, `Ctrl+U` `Ctrl+D` | Scroll messages |
| `k` / `j` in messages | Select older / newer message |
| `r` / `e` / `d` | Reply / edit / delete the selected message |
| `o` | Open the selected message's link or attachment |
| `Alt+Enter`, `Ctrl+J` | New line while typing |
| `Up` in an empty message box | Edit your last message |
| `Enter` on a 🔊 channel | Join voice |
| `m` / `D` / `X` | Mute / deafen / leave voice |
| `S` / `P` | Share your screen (Go Live) or stop / pause |
| `Enter` on a LIVE person | Watch their stream |
| `W` | Stop watching |
| `V` | Show / hide the watched stream inside chinwag |
| `,` | Settings |
| `?` | Help |
| `q`, `Ctrl+C` | Quit |

## Settings

Press `,` to open the settings. `↑`/`↓` choose a setting, `←`/`→` change
it (`Shift` for 5 dB steps on the mic sensitivity), `Esc` closes. Changes
apply right away (including new audio devices during a call) and are saved
to `~/.config/chinwag/config.toml`, which you can also edit by hand:

```toml
[voice]
mic_threshold_db = -50   # level that turns your mic on; lower = more sensitive
# input_device = "pipewire:alsa_input.pci-0000_00_1f.3.analog-stereo"
# output_device = "..."  # leave out to follow the system default
join_muted = false

[stream]
quality = "720p30"       # 480p30 … 1440p60; above 720p30 needs Nitro
audio = "ask"            # ask, none, or desktop (sound shared with the screen)
watch_in = "window"      # where watched streams show: window, terminal, both

[notifications]
enabled = true
show_text = true
```

The mic sensitivity row shows a level meter: talk normally and set the line
so the bar passes it while you speak and stays below it when you're quiet.
Outside a call the meter opens your microphone locally; nothing is sent.

With PipeWire running, the device list shows PipeWire's devices by name;
otherwise it lists ALSA devices. The environment variables
`CHINWAG_NOTIFICATIONS=0` and `CHINWAG_STREAM_QUALITY` still work and
override the file for one run; `CHINWAG_CONFIG` points to another file.

## Troubleshooting

- `chinwag --check` connects without the UI and prints a short summary
  (counts only), which is useful to test a connection.
- Logs go to `~/.local/state/chinwag/chinwag.log`. Set `RUST_LOG=debug` for
  more detail. Tokens are never logged.

## How it works

The workspace has four crates:

- `chinwag-core`: the Discord client library, with no UI code. It handles the
  gateway (zlib-stream, heartbeats, identify/resume, reconnects), the REST API,
  and an in-memory store with permission calculation and read states. A future
  GTK front end can reuse it.
- `chinwag-voice`: voice connections, built on
  [songbird](https://github.com/serenity-rs/songbird) (voice gateway, UDP,
  encryption, DAVE via [davey](https://github.com/Snazzah/davey), Opus) with
  [cpal](https://github.com/RustAudio/cpal) for the microphone and speakers.
- `chinwag-stream`: Go Live screen sharing: the stream's voice connection
  with DAVE, H.264 encoding (OpenH264), RTP/RTCP with keyframe requests and
  retransmissions, and capture through xdg-desktop-portal + PipeWire.
- `chinwag`: the ratatui terminal UI.

To Discord, chinwag looks like the web app in Chrome on Linux: it sends the
same client properties, headers and gateway capabilities, and reads the current
client build number from discord.com at startup. The protocol details come from
the community-maintained [Discord Userdoccers](https://docs.discord.food).

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).