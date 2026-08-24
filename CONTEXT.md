# Project Discovery Context

This context defines the language used to describe project discovery boundaries and recognized projects.

## Language

**Projects root**:
The user-supplied directory that bounds project discovery.
_Avoid_: Project root, because it is ambiguous.

**Project directory**:
A directory recognized as a project within the projects root by a known project/build manifest. VCS metadata or artifact-shaped children alone do not establish it.

**Candidate artifact**:
A recognized rebuildable artifact directory considered for cleanup within a project directory.

**Activity timestamp**:
The newest mtime among a candidate artifact and all descendant filesystem entries, including symlinks without following them.

**Staleness threshold**:
The positive whole-day age, defaulting to 7 days, at which an activity timestamp is stale after exact 24-hour elapsed-time comparison.

**Uncertain candidate**:
A candidate whose activity cannot be completely assessed because of an unreadable or changed filesystem state; it is preserved and reported as incomplete.
