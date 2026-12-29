# Update Log

## 2026-12-29

* **Create**: Established the knowledge bundle for `acp-harness`, covering the
  project overview, architecture, the eight agent shapes, invariants, pitfalls,
  the six module references, and four operational runbooks.
* **Update**: Recorded that the gap-closing pass is uncommitted on `main`.
* **Create**: Added the [review record](/operations/review-2026-12-29.md) for the
  completed independent review — 18 findings, six of them high-severity or above.
* **Update**: Strengthened the path-containment and compaction rules in
  [invariants](/invariants.md) after the review showed the original wording allowed
  the failures it was meant to prevent.
* **Update**: Noted in [build and test](/operations/build-and-test.md) that tests
  run on tmpfs and cannot reproduce ext4 inode-reuse races.
