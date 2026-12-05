# image-uncommitted-write

rank: 17  
status: open

**Effect:** the title wrote past its interpreter's stack and the run stopped.

**How sure:** seen twice: ds-main-3 (a write, +0x51412d9) and cb-pre2
(2026-12-05, a read at +0x5141822 of a reservation's uncommitted page, the
same interpreter function), each in one run of many.

## Next

- [ ] When it happens again, read the crash report (it names the reservation,
      the stack and what registers point at) and find where the bad index came
      from.
