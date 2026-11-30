# Tests that fail from shared state

Not a ranked problem.

- [ ] Diagnostics: `trail::tests::` `a_note_tells_the_steps_and_where_memory_and_load_differ`,
      `a_write_of_empty_bounds_is_noted` and
      `only_empty_bounds_that_appeared_are_noted`, about one suite run in
      eight. `note` gives up where another test holds its maps (`try_lock`),
      and their memory is the C heap's, which other tests' trails may name.
      Which of them fails moves as tests are added.
- [ ] `shadow::tests::marked_pages_go_back_by_the_bytes_the_gpu_changed`,
      about one run in five beside the other `shadow::` tests.
- [ ] In-place tests that unmap a view right after letting its copy go
      (`inplace::tests::loose_memory_of_a_view_is_in_page_tables`,
      `memory::tests::writes_in_place_are_dropped_and_withhold`), about one
      suite run in five: another test's page table names the copy until its
      next submission. Tests that make tables name copies take
      `memory::tests::tables()`; draw tests' tables do not. Compare two
      builds by alternating their runs: rates drift over minutes.
- [ ] `resource::tests::title_textures_are_resident_once_the_gpu_may_reach_them`,
      about one suite run in 20; passes alone.
- [ ] `bindless::tests::placed_textures_made_and_resident_later_are_read`:
      its texture is sometimes made before the first look.
- [ ] Rare, not looked into:
      `inplace::tests::a_pool_is_used_in_place_and_released_after`,
      `watch::tests::writes_through_another_mapping_mark_the_tracker`, and
      (diagnostics, both at once) the `shadow::tests::` named
      `shader_writes_in_video_memory_*`.
