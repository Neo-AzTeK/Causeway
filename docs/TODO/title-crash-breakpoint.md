# title-crash-breakpoint

rank: 9  
status: open

**Effect:** the title stopped on a failed internal check once.

**How sure:** reproduced only with in-place writes (then a probe, now the
default), where two objects in the report lie in a page a shader had just
written in place (`memory-misses`): there it looks like a symptom of that. Not known for the
first stop. A second stop, without probes (s-base-on-2, about 9 min into
the world): the title's breakpoint on several threads, its crash report
naming `0x80004001` (E_NOTIMPL) with its tile heap nearly full (3795 of
3977 MB) and the texture queue out of room.
