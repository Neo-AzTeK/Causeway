# title-crash-breakpoint

rank: 9  
status: open

**Effect:** the title stopped on a failed internal check once.

**How sure:** reproduced only with `VICTORY_PROBE_INPLACE_WRITES=1`, where two
objects in the report lie in a page a shader had just written in place
(`memory-misses`): there it looks like a symptom of that. Not known for the
first stop.
