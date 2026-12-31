# Security

## Reporting a vulnerability

Please report it privately and do not open a public issue. On the repository's
Security tab choose [Report a vulnerability](https://github.com/auron-labs/oxiclean/security/advisories/new)
and say what you ran, on which distribution, what you expected and what
happened. A way to reproduce it helps most.

## Supported versions

Only the latest release.

## What counts

OxiClean deletes files and runs commands as root, so these are the reports that
matter most:

- a file removed that it promises to keep, or a removal outside the directory it
  checked (a link, a mount or a swapped directory in the way)
- a command run with privileges that somebody else could replace or steer,
  through `$PATH`, the environment or a directory that others can write to
- terminal escape sequences or forged lines in what it prints
