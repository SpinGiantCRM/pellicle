# Security

pellicle captures screens and runs code inside games (the Vulkan layer and the
OpenGL shim), so security reports are welcome.

Please report a vulnerability privately through GitHub: **Security → Report a
vulnerability** on this repository. Don't open a public issue for it.

Useful to include: what an attacker can do, the affected crate and version or
commit, and steps or a proof of concept. You'll get an answer when the report has
been looked at; fixes are released as soon as they're ready, with credit if you
want it.

Areas of interest: the broker's socket and approval flow
(`~/.config/pellicle/broker-allowed`), the game-capture socket and protocol, the
layer and shim running in game processes, and parsing of anything that crosses a
process boundary.
