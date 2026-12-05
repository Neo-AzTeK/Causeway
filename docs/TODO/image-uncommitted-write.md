# image-uncommitted-write

rank: 17  
status: open

**Effect:** the title's bytecode interpreter reads or writes through a wild
operand index (or takes a wild opcode) and the run stops. Four occurrences:
ds-main-3, rb-ip0-3, uav-1, cb-pre2.

**Cause so far:** a few bytes of a rig program the title had loaded are
overwritten in memory later. The file's bytes, the load and the interpreter
are right: the same programs read from a healthy run hold valid indices where
the crashes read garbage, and the other bytes dumped at the crashes match.
The uncommitted page is only where a wild index lands. What was written looks
like float data (once an empty box: three +FLT_MAX, three -FLT_MAX).

**Writer: not found.** Page trails of the two crashes that have them show no
write of ours (disk load, kernel read, copy-back) after the load. GPU writes
in place leave no trail; one crash had in place off. Left: title code on the
CPU (possibly misled by something we return), GPU writes in place, or a write
of ours that no trail sees. The same family as `inplace-float-overwrite`:
two of the four crashed after its fix.

## Next

- [ ] Merge `claude/iuw-rig`'s second commit in the next gate pass: an
      unhandled crash report saves the 64 KiB pages the registers point into
      (full check chain passed, no gate smoke yet). Until then a repeat shows
      only the report's words and the title's minidump.
- [ ] On the next crash with those pages: how many bytes were overwritten,
      where they start and what they are; compare with the same program in a
      healthy run's memory (problem notes: addresses repeat between runs).
- [ ] If the bytes do not name the writer, watch the program's pages for
      writes after load (a write watch on a title address range; the
      programs never changed over one healthy 150 s run).
