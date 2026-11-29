# untranslated-shaders

rank: 8  
status: open

**Effect:** some programs do not translate or are refused by the validator.

**How sure:** counted; picture effect a guess.

## Next

- [ ] Mesh programs whose outputs pass the host's size limit: choose mesh-as-
      compute per program; lowering the declared maxima does not help.
- [ ] Refusals with a lead: lane mask read as data, `v_permlanex16_b32`.
- [ ] Without a lead yet: structured buffer of unknown stride, a descriptor
      read as data.
