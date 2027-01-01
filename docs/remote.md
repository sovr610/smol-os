# TermOS from a browser, a phone and another computer

Three ways to the TermOS that runs on your computer, all off until you use
them:

- **In a browser or on a phone:** the whole screen, your agents with Allow
  and Deny, and a notification when one needs you.
- **A link to look:** somebody else sees one session, and can do nothing.
- **From another computer:** `termos remote`, over your own SSH.

## In a browser

1. Open **◆ Menu → Apps → Remote access** (`web.open` in the palette),
   press `o` and then `y` to switch it on.
2. Press `a`, choose what the new device may do, and press Enter. TermOS
   shows a code and a picture of it.
3. Scan the picture with the phone, or open the address in a browser and
   type the code. It works once, within five minutes.

The device then stays signed in for 30 days (`days` in the settings). Safari
forgets a page that was not opened for a week, unless it is on the Home
Screen: sign in again then.

### What a device may do

| Right | It can |
| --- | --- |
| look | see the screen |
| look and answer agents (suggested) | also see your agents, and allow or deny what they ask |
| everything, typing too | do all that you can do at the computer |

**Who may type can run any command on your computer.** Give that only to a
device that you keep locked.

In the window, Enter changes what a device may do and `x` signs it out. Both
count at once, also for a page that is open. When a device signs in, TermOS
says so in every session.

A device that only looks never changes the size of your session. While
somebody watches, the status line says so (`1 watching`).

### The way there

TermOS listens on your computer's own address only
(`http://localhost:8722`), so that nothing from outside reaches it. To reach
it from a phone, put something in front that has a name and a certificate:

- **Tailscale** (or another private network): install it on the computer and
  the phone, then run once on the computer:

  ```bash
  tailscale serve --bg 8722
  ```

  The window then shows the address, `https://<computer>.<network>.ts.net`.
  Only your own devices, and people you let into your network, reach it.
  Do not use `tailscale funnel`: that opens it to everybody.
- **An SSH tunnel**, from another computer:

  ```bash
  ssh -L 8722:localhost:8722 myserver
  ```

  Then open `http://localhost:8722` there.
- **Your own web server** with a name and a certificate: pass everything,
  WebSocket included, to `127.0.0.1:8722`, and name it in the settings:
  `names = ["termos.example.org"]`.

### At home, without any of these

Press `h` and then `y` in the window to open TermOS to your home network too. The address
is `https://<address of your computer>:8723`.

- **The browser warns you**, because nobody vouches for TermOS's own
  certificate. Before you go on, compare the SHA-256 that the browser shows
  with the one in the window. If they differ, somebody is in between: stop.
- **Notifications do not work** there. Browsers give them only to an address
  with a certificate they trust.
- Only devices with an address of a home network are answered. On a network
  with strangers (a café, a hotel, an office), leave it off.

### Notifications

On the page, open **⋮** and choose **Tell me when an agent needs me**.

- **iPhone and iPad:** first add the page to the Home Screen (Share, then
  Add to Home Screen) and open it from there. It may ask for a code again.
- A notification comes when an agent asks, fails or is done, and nobody has
  seen to it for 20 seconds (`alert-after`). If you sit at the computer and
  answer, the phone stays quiet.
- It says which agent and in which folder, **never what it asks**.
- It travels through the service of your browser's maker (Apple, Google,
  Mozilla or Microsoft), encrypted so that only your browser can read it. The
  service sees that something came, and when.

### Answering an agent

**Agents** on the page lists them, those that need you first. **Allow** can
be pressed once all of the request has been on the screen: scroll to its end.
A question that has only just come up cannot be answered for a moment, so
that a tap meant for something else does not count. What could not be shown
whole can only be answered at the computer. After each answer, and when the
list moves, the buttons rest for a moment: a second tap must not hit the next
question.

Anthropic's and OpenAI's own phone apps do this for sessions of their
subscriptions. This page also covers API keys, TermOS's own agent and the
[harness](harness.md).

### Keys

- On a phone, the bar at the bottom has Esc, Tab, Ctrl, Alt and the arrows.
  Ctrl and Alt count for the next key: Ctrl, `b`, `c` opens a workspace.
- Drag up and down to scroll. `A−` and `A+` change the size of the text.
- Some keys stay the browser's, such as Ctrl+W and Ctrl+T. Add the page to
  the desktop or the Home Screen to have most of them.

## A link to look

In the same window, `s` makes a link for the session it is in, for 1 hour,
8 hours or a day. `c` copies it, past the clipboard history; it is shown only
then.

- Who opens it **sees all that is on that session's screen**, in every
  workspace you go to. They cannot type, and get neither your clipboard nor
  your agents' questions.
- They have to reach the address: for somebody outside your home, let them
  into your private network.
- It ends with its time, with the session, when TermOS stops, and at once
  with `x`.
- The window with your sign-in codes stays hidden to them.

## From another computer

```bash
termos remote myserver
```

`myserver` is anything `ssh` takes: a name from `~/.ssh/config`, or
`user@host`. Your terminal here draws the TermOS there.

- **Against `ssh -t myserver termos`:** pictures and your keyboard work as
  in any window of this terminal, and the connection comes back by itself.
- **When the laptop sleeps or the network changes**, a line at the top says
  so and TermOS keeps trying, every 20 seconds at most. The session goes on
  there meanwhile. Ctrl+C gives up. What you type while it is away is
  dropped.
- Connecting again cannot ask for a password: use a key, with `ssh-agent`
  when it has a passphrase.
- `-t NAME` chooses the session.
- **TermOS has to be on both**, in the same version. Where it is missing:

  ```bash
  termos remote --install myserver
  ```

  It asks first, then copies this program to `~/.local/bin/termos` there.
  Both need the same system and processor; otherwise see
  [installing.md](installing.md).
- Nothing else has to be set up: windows there use `xterm-256color`, which
  every system knows, and TermOS puts [`tos`](tos.md) into their `PATH`.

## Settings

```toml
[web]
enabled = false          # TermOS in a browser or on a phone
port = 8722              # on this computer's own address
home-network = false     # also directly for devices at home
home-port = 8723
names = []               # further names, such as "termos.example.org"
days = 30                # how long a device stays signed in
alert-after = 20         # seconds before phones are told (0: never)
```

## What is kept where

In `~/.local/state/termos/web/`, readable only by you:

- the devices, with hashes of what signs each one in. The file itself signs
  nobody in, and agents in the sandbox do not see it. It also has the addresses for notifications.
- the page's own keys: its certificate at home, and the one that signs
  notifications. They open nothing of yours.

Codes and links are written nowhere.

## Limits

- **A program that runs as you** outside a sandbox can do what you can, this
  included. The code is shown in TermOS's window only, where no command or
  agent can read it or press keys.
- **A phone that is signed in** opens TermOS for who unlocks it. Lost it?
  Sign it out with `x`.
- `termos remote` needs Linux or macOS on the other side. From Windows it
  works with the `ssh` that Windows has.
- Links in a session over there are copied, not opened: another computer
  should not open pages on yours.
- Somebody on your home network can try ten codes, and can take up the places
  for connections at home. They keep you neither from adding a device nor
  from your own computer's address.
- Notifications follow the standards and read its example right, but have not
  been tried with a real phone yet. Nor has Tailscale.
