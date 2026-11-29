# host-bugcheck

rank: 16  
status: on watch

**Effect:** Windows stops with 0x10E (video memory manager) after a GPU reset or
stall.

**How sure:** none since resets stopped.

## Next

- [ ] On the next 0x10E stop or device removal, keep the dump and find which
      allocation the failed lock lacked, before any fix.
