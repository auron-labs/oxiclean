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
The point in time representing the most recent observed activity for a candidate artifact.

**Staleness threshold**:
The minimum age required before a candidate artifact may be considered stale.

**Uncertain candidate**:
A candidate whose eligibility cannot be established completely and is preserved.

**Artifact family**:
A marker-supported set of rebuildable artifact names.

**Generated-shape guard**:
Conservative evidence required before an ambiguous artifact name is eligible.
