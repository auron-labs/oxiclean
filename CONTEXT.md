# Project Discovery Context

This context defines the language used to describe project discovery boundaries and recognized projects.

## Language

**Projects root**:
The user-supplied directory that bounds project discovery.
_Avoid_: Project root, because it is ambiguous.

**Project directory**:
A directory recognized as a project within the projects root by a known project/build manifest. VCS metadata or artifact-shaped children alone do not establish it.
