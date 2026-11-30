# pipeline-library-wine

rank: 28  
status: open

**Effect:** under vkd3d-proton the host pipeline library is not made ("no
host pipeline library: pipelines are not kept"), so every run rebuilds every
pipeline: slow starts and stutter on the laptop. The test
`pipeline::library::tests::a_rejected_blob_gives_an_empty_library` fails
under Wine for the same reason ("an empty library").

**How sure:** the log line and the failing test; the cause inside
vkd3d-proton's pipeline library support is not looked at. Speed, not the
picture: after the problems above.

## Next

- [ ] Why `CreatePipelineLibrary` refuses here (an empty blob, a size, a
      version), and whether vkd3d-proton's own disk cache makes it moot.
