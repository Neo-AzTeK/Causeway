# descriptor-slots

rank: 4  
status: open

**Effect:** draws and dispatches dropped for lack of descriptor slots.

**How sure:** rare on the GTX 1070 (capped heap) now, not gone: slots still
ran out in some runs, on `main` too.

## Next

- [ ] Slots are held until lists finish, so slow GPU work can use them up (not
      proven to be why they ran out). Log which users hold them at the peak.
- [ ] Page tables' views of title memory take several times the slots they
      used to; not looked into (long copies in view pieces are a lead).
- [ ] Dynamic descriptor slots run near their limit in every recent run, with or without the rectangle fix, and run out briefly about once per run.
- [ ] Run on an uncapped host (AMD).
