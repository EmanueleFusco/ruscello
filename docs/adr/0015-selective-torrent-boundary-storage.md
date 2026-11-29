# ADR-0015 — Store unselected torrent boundary fragments privately

## Context

BitTorrent v1 checks hashes over pieces of the concatenated file stream. A piece required by a
selected file can also contain bytes belonging to an unselected file. Writing those bytes to the
ordinary output path can create partial files the user never selected.

## Decision

Keep requesting and verifying whole required pieces. The filesystem backend stores the unselected
intersection of each received block in application data, under the torrent info hash. The selected
bytes use their normal destination. Verification and seeding use the private fragments when available
and can read existing bytes from the ordinary paths. Selecting a previously skipped file moves its
retained fragments into that file and syncs the output before removing the cached copies. A deletion with files removes
the private data as well.

## Alternatives

Discarding the intersection prevents hash verification and seeding. Writing it to the ordinary
output creates user-visible partial files. An offset-indexed sparse partfile would also avoid these
files, with additional durable range bookkeeping.

## Consequences

Traffic can exceed the selected file size by the bytes in shared required pieces. Progress counts
selected files. The private storage persists across restarts and is validated through the existing
piece hashes. Existing user files remain available for validation. No migration removes files
previously created at ordinary output paths.
