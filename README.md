# reclogin

The login screen of LevitateOS and AcornOS. It draws straight to the screen,
with no X server, compositor or desktop toolkit under it, and starts Wayland
and X desktops.

- Password login, changing an expired password, other users, restart, shut
  down and sleep.
- An on-screen keyboard, touch, several monitors and several keyboard layouts.
- Optional automatic login, and an optional guest whose files are erased after
  logout. Both are off unless you turn them on.
- The part you see runs as an account without rights, has no network and can
  write no files. A separate program checks the password through PAM.
- If the login screen cannot run, the text logins on consoles 1 to 6 are still
  there.

## Use

reclogin is installed with the desktop of
[LevitateOS](https://github.com/LevitateOS/LevitateOS) and AcornOS, as the
package `login-screen`. Its settings are in `/etc/reclogin.conf`; the file
explains each one:

```
autologin = mira     # sign this user in when the computer starts
guest = on           # offer the guest
```

Automatic login waits until a screen is connected. The screen turns off after
600 seconds without use, unless `idle_seconds` says otherwise (0 is never),
also where the comment in the file names another default.

It works with systemd and with OpenRC (elogind). Its PAM files are written for
LevitateOS and AcornOS; on another distribution you would have to write your
own.

## Get and build it

reclogin is built inside the LevitateOS repository, with the crates it shares.
It needs Rust 1.93 or newer and the development files of PAM, libinput and
libxkbcommon (on Fedora: `pam-devel`, `libinput-devel`, `libxkbcommon-devel`).

```sh
git clone --recurse-submodules https://github.com/LevitateOS/LevitateOS.git
cd LevitateOS
cargo build --release -p reclogin
```

To see the login screen as a picture, without starting it:

```sh
target/release/reclogin-greeter --render-png login.png \
    --brand-dir tools/reclogin/assets/levitateos \
    --state tools/reclogin/assets/dev/state-levitateos.json
```

## Limits

- While a desktop is open, nobody else can sign in through the login screen.
  Log out first, or use a text login.
- There is no screen reader, magnifier or high-contrast mode.
- A home folder that is unlocked by the user's password does not work with
  automatic login.
- The list of desktops does not scroll when there are more than fit.
- It has had much less use on AcornOS than on LevitateOS.

How it works, step by step, and the rest of the limits are in
[docs/how-it-works.md](docs/how-it-works.md).

## Licence

MIT or Apache-2.0, as you choose ([LICENSE-MIT](LICENSE-MIT),
[LICENSE-APACHE](LICENSE-APACHE)). The fonts Newsreader and Instrument Sans in
`assets/fonts` are under the SIL Open Font License 1.1; the licence texts are
beside them. The background pictures in `assets/*/backgrounds` were made for
this project with an AI image model and are under the same licences as the
code.
