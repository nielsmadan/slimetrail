# Security Policy

## Reporting a vulnerability

Use [GitHub private vulnerability
reporting](https://github.com/nielsmadan/slimetrail/security/advisories/new). Do not open a public
issue. Include the affected version, impact, and reproduction steps. Security reports are
prioritized, but this solo-maintained project has no guaranteed response time.

Fixes target the latest published version. Pre-1.0 versions are not maintained in parallel.

## Trust model

Agent transcripts hold private conversations, code and possibly secrets, and slimetrail copies their
text into its index. The index directory must be 0700 and its files, locks and journals 0600;
slimetrail rejects existing insecure, symlinked or multiply linked index files, and any overlap
between the index and a session store in either direction. Discovery does not follow symlinks
recursively into unrelated stores.

Slimetrail only reads agent stores. It never opens an agent's database through SQLite, which could
modify its sidecars; it reads private snapshot copies instead. Diagnostics leave out entry text, but
ordinary query output deliberately includes transcript text, titles, paths and identifiers. Treat
that output, and any log of it, as sensitive.

Tests use synthetic fixtures only. The opt-in real-store benchmark uses a separate private index,
records only aggregate metrics and removes its workspace when it ends.

In-scope vulnerabilities include writes to an agent's store or its sidecars, index files or
snapshots readable by other users, symlink or path tricks that make slimetrail read or write outside
the selected stores and its index, transcript text leaking into diagnostics, and terminal escape
sequences from a transcript reaching the terminal unescaped in text output.
