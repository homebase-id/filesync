# What other programs on a computer do to Drive

What a virus scanner, a VPN or a proxy on the user's computer was seen to do, and what it means
for Drive and its tests. Each fact says whether it was **[verified]** (measured, with where and
when) or is **inferred**.

## ESET: "HTTPS traffic scanning" holds short HTTP bodies back

**[verified]** 2026-12-17, Windows 10 Home 19045, ESET NOD32 Antivirus 20.0.7.0, not elevated,
the setting changed by hand between measurements (filesync #599):

- With ESET's **HTTPS traffic scanning** on (SSL/TLS filtering; it was on there when the
  measuring began, whether by default wasn't checked), a plain-HTTP answer whose declared
  `Content-Length` is 64 KiB or less is held back until its body is complete or the
  connection closes. The header arrives at once; the body's bytes are
  delayed, not dropped. A body declared at 128 KiB or more is passed on as it comes. (Only
  powers of two were tried: the edge is between the two.)
- It holds on loopback too, and for any program: seen with PowerShell's sockets and with
  Rust test binaries.
- That one setting alone toggles it: off, with the rest of ESET on, nothing is held; on, it
  is (a VPN's services were stopped in those runs; the hold followed the switch both ways). "Pause protection", HIPS, device control and Internet protection change nothing. An
  elevated `netsh wfp show filters` shows ESET Security as the only third-party callout on
  every TCP connect and accept, and nothing on the stream layer; a VPN's services, Windows
  Defender and the Windows firewall were ruled out.
- ESET's real-time file scanning is not what slows the property tests there: off, they ran
  about 10% faster.

What it means:

- **Tests** that send part of a short HTTP body over loopback and expect to read it fail on
  such a PC. `client::tests::a_stalled_body_times_out` did, every run; it now declares
  131,072 bytes. A new test of that kind should declare 128 KiB or more.
- **Drive's own traffic is not held** (inferred): it is HTTPS, and ESET's default
  "Automatic" mode scans browsers and mail programs only
  ([ESET's help](https://help.eset.com/eav/16.0/en-US/idh_config_epfw_ssl.html)). Drive
  syncs with the setting on (**[verified]** on one PC, the same day, from its daemon's log;
  reported, not checked, on a second).
- **The tray's local pages are not held** (inferred from the code): `respond` in
  `crates/hbsync-app/src/local_http.rs` writes the whole body with its `Content-Length` and
  `Connection: close`.

## Something that intercepts Drive's HTTPS

Inferred, not seen: Drive verifies a server's certificate against webpki's roots
(`webpki-roots`, in `ureq` and in `crates/hbsync-homebase/src/notify.rs`), not the system's
store. A program that puts its own certificate in the way (ESET set to scan every
application, another virus scanner, a company's proxy) is refused. No code tells that case
apart, so it most likely reads as "can't reach the server", while a browser on the same
computer reaches it.

If a user reports that: suspect HTTPS interception first, and look at who issued the
certificate the server seems to have (ESET's own CA, say).

Decided 2026-12-17: nothing is built for it now. The two ways out, should it come up:

- a clear message when the issuer is unknown: Drive stays strict;
- the system's store (`rustls-platform-verifier`): Drive works behind the interceptor, which
  can then read the app's token (the files stay encrypted end to end,
  [spec/encryption.md](spec/encryption.md)).
