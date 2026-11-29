# image-uncommitted-write

rank: 17  
status: open

**Effect:** the title wrote past its interpreter's stack and the run stopped.

**How sure:** seen once.

## Next

- [ ] When it happens again, read the crash report (it names the reservation,
      the stack and what registers point at) and find where the bad index came
      from.
