# pipeline-library-wine

rank: 28  
status: fixed

**Effect:** under vkd3d-proton the host pipeline library is not made ("no
host pipeline library: pipelines are not kept"), so every run rebuilds every
pipeline: slow starts and stutter on the laptop.

**Cause:** the empty library was asked for with an empty slice, whose pointer
is dangling, not null; vkd3d-proton refuses that with `E_INVALIDARG`. It is
now asked for with a null blob of length 0 (`pipeline::library::empty`).
`a_rejected_blob_gives_an_empty_library` failed under Wine before and passes
now, with a serialize and reopen of the library. Idea from the foxhound fork.

**Seen in runs:** two Wine runs in a row on `fork-ideas` (Series S): the
first makes and saves the library, the second loads it, starts the title's
pipelines early, and draws dropped while compiling fall to near none.
