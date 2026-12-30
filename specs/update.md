# Update

What `install.sh`, and so `fleetos update`, does when a release has no file for this machine yet.
The Mac files join a release after the Linux ones: minutes later, or much later when GitHub has no
Mac free.

## Requirements

- R-001: On a machine FleetOS publishes files for, a download that fails changes nothing: the
  installed fleetos stays, the daemon is not restarted, and nothing is built.
  Why: on 2026-12-29 an update just after a release built from source instead, for minutes, and the
  result called itself `0.1.15 (local build)`.
  - AC-001: Given a release without this machine's file, when the installer runs, then it fails, names
    the release and what is missing, says to try again later, and leaves the installed fleetos.
  - AC-002: Given a server that fails, when the installer runs, then it says the download failed and
    with which status, and leaves the installed fleetos.
  - AC-003: Given a file that does not match its checksum, when the installer runs, then it does not
    install it.
- R-002: It does not wait for the file.
  Why: nothing tells when it is there, and it may never come, so waiting would be asking again and
  again.
- R-003: A release with this machine's file is installed from it.
  - AC-004: Given such a release, when the installer runs, then its fleetos replaces the installed one.
- R-004: Building from source is for `--build`, a checkout, and a machine no file is published for.
