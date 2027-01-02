# Parity list

One row per item of the v0.6.3 UI inventory ([docs/ui-inventory.md](docs/ui-inventory.md)), numbered as there.
`app/tests/parity_list.rs` reads the inventory and this table: every ported inventory id needs a row, and every
proof name must match a `fn` under `rune/` or a scene.

- **phase** is the phase that builds the item's screen. That phase splits a long item (one that names more than one
  action) into sub-rows like `U2.19.3`, one per action, and fills its proof.
- **proof** is `pending`, or the names of the tests or scenes that prove the item, separated by `, `.
  A scene is named after its frame (`today`, `today-dark`). `pending` passes until every row has to be filled.
- **U3.6** has one sub-row per key: the inventory line's `;` parts are U3.6.1 to U3.6.7, and a key the line folds
  into one part but that acts on two screens gets its own later row (U3.6.8). Every row goes in this one table.
- U2.32, U4 and U6 have no rows: U2.32 is not ported and U4 and U6 list no items.

- **A known difference from v0.6.3**: when naming a lecture is refused, the message is shown under the usual title
  for a failed naming, where v0.6.3 used the refusal's own text as the title.
- **A known difference from v0.6.3**: "open folder" waits for the system's program to end and shows its error
  (the program's own text, or that it took too long); v0.6.3 only started the program and answered at once.
- **A known difference from v0.6.3**: making a class in a library whose folder is gone says
  "Library folder not found: <path>", where v0.6.3 showed the system's own text for the missing folder.
- **A known difference from v0.6.3**: reading a study file gives it as typed data, so a study file whose fields are
  not of the types the app reads is an error with the parser's text (for example an `id` that is a number, or `cards`
  that is not a list), where v0.6.3 gave whatever JSON the file held.
- **A known difference from v0.6.3**: a provider the app does not know is refused as "Unknown provider: x", where
  v0.6.3 showed "unknown provider: 'x'".

| id | item | phase | proof |
|---|---|---|---|
| U1.1 | Today, or First run with no library, and the settings read error | P5 | today, today-dark, first-run, first-run-dark, settings-error, u1_1_settings_error_shows_retry_and_recovers_to_today_or_first_run |
| U1.2 | First run | P5 | first-run, first-run-dark, u2_9_first_run_choose_folder_add_class_and_join_shared_library |
| U1.3 | Library Ask | P9 | ask-library, ask-library-dark, u1_3_library_ask_opens_the_newest_chat_and_cites_across_classes |
| U1.4 | Jobs | P7 | jobs, jobs-dark, u2_23_jobs_filter_select_cancel_and_copy_log |
| U1.5 | Settings | P11 | pending |
| U1.6 | Class workspace | P6 | class-overview, class-overview-dark, class-read, u2_11_class_tabs_open_their_screens_and_read_picks_the_last_opened |
| U1.7 | The `prompt` deep link | P9 | u1_7_a_prompt_is_sent_once_on_arrival |
| U2.1 | Top bar | P4 | shell, shell-dark, the_window_is_titled_arbor_sized_1100_by_760_and_centred |
| U2.2 | Sidebar | P5 | today, today-library-menu, today-library-menu-dark, u2_2_sidebar_add_class_remove_library_and_icon_picker |
| U2.3 | Sidebar state | P4 | shell, shell-narrow, shell-narrow-dark, effective_sidebar_open_respects_1024_breakpoint_until_toggled, round_trip_persists_all_fields |
| U2.4 | Status pill and its menu | P4 | shell-status-menu, status_pill_transitions_match_library_status_spec |
| U2.5 | Log drawer | P4 | shell-log-open, log_lines_are_capped_at_5000_and_track_unread |
| U2.6 | Toasts | P4 | shell-log-open, failed_job_toast_action_opens_log_drawer_and_dismisses_toast |
| U2.7 | Sync-conflict banner and dialog | P7 | sync-conflict, sync-conflict-banner, u2_7_sync_conflict_opens_resolves_each_file_and_continues, u2_7_a_sync_can_be_aborted |
| U2.8 | Today | P5 | today, today-dark, u2_8_today_start_review_flushes_refreshes_and_opens_nearest_exam_cards |
| U2.9 | First run actions | P5 | first-run, first-run-dark, u2_9_first_run_choose_folder_add_class_and_join_shared_library, core_backend_first_run_choose_folder_and_create_course_on_scratch_library |
| U2.10 | Lecture column | P6 | class-overview, rename-lecture, u2_10_lecture_column_filters_ticks_and_renames, core_backend_class_workspace_on_scratch_library |
| U2.11 | Class tabs | P6 | class-overview, u2_11_class_tabs_open_their_screens_and_read_picks_the_last_opened |
| U2.12 | Selection tray | P6 | class-selection, u2_12_ticks_make_the_scope_and_clear |
| U2.13 | Voice prompt button | P6 | u2_13_voice_prompt_is_copied_for_the_ticked_lectures |
| U2.14 | Narrow class workspace | P6 | class-narrow, u2_14_the_column_becomes_a_sheet_when_narrow |
| U2.15 | Add files | P7 | u2_15_add_files_imports_and_reports |
| U2.16 | No digests yet | P6 | u2_16_read_empty_digests_state |
| U2.17 | Read | P6 | class-read, class-read-dark, u2_17_read_loads_digest_chips_concepts_stats_and_links, u2_17_read_progress_restores_and_writes_forward_only_throttled, u2_17_read_selection_toolbar_make_card_and_ask_about_this, u2_17_read_long_250_block_document_selection_and_block_keys, core_backend_read_markdown_and_reading_state_on_scratch_library |
| U2.18 | Overview | P6 | class-overview, class-overview-dark, u2_18_overview_loads_and_saves_the_exam_date_and_plan_ticks |
| U2.19 | Cards | P8 | flashcards, flashcards-dark, flashcards-flipped, flashcards-flipped-dark, no-deck, no-deck-dark, u2_19_cards_flip_grade_modes_sessions_restart_and_anki_export, core_backend_scratch_library_exports_anki_from_cards |
| U2.20 | Quiz | P8 | quiz, quiz-dark, quiz-answered, quiz-answered-dark, u2_20_quiz_select_submit_score_navigation_and_restart |
| U2.21 | Map | P10 | map, map-dark, map-empty, map-empty-dark, map-highlighted, b45_graph_layout_matches_typescript_golden_fixtures, u2_21_map_loads_selects_highlights_opens_sources_and_starts_jobs, core_backend_scratch_library_loads_concept_graph_on_map |
| U2.22 | Ask | P9 | ask, ask-dark, ask-streaming, ask-streaming-dark, ask-slash, ask-dictation, ask-rename, u2_22_chats_are_renamed_deleted_and_hidden, u2_22_answers_cite_make_study_jobs_and_drop_the_scope, u2_22_a_notes_citation_scrolls_to_its_heading_or_to_the_notes, u2_22_the_focus_passage_goes_with_one_question, u2_22_drafts_stay_with_their_chat, u2_22_dictation_writes_into_the_draft_and_cancels |
| U2.23 | Jobs | P7 | jobs, jobs-dark, u2_23_jobs_filter_select_cancel_and_copy_log, core_backend_jobs_on_scratch_library |
| U2.24 | Update review dialog | P7 | update-review, update-review-replace, u2_24_review_sends_its_ranges_and_held_rows_act |
| U2.25 | Same-name dialog | P7 | same-name, same-name-replace, u2_25_same_name_warns_before_a_replace_and_imports_the_choices |
| U2.26 | Search | P4 | search-open, search-open-dark, search_palette_debounces_groups_navigates_and_opens_target_route, search_hit_targets_match_desktop_routes |
| U2.27 | Settings › General | P11 | pending |
| U2.28 | Settings › Provider | P11 | pending |
| U2.29 | Settings › Library | P11 | pending |
| U2.30 | Settings › Sync | P11 | pending |
| U2.31 | Settings › Shortcuts | P11 | pending |
| U3.1 | Global keys | P4 | global_shortcuts_match_u3_1, typing_and_modal_guards_follow_b40, escape_closes_search_status_menu_and_mobile_sidebar_in_order |
| U3.2 | Cards keys | P8 | u3_2_cards_keys_flip_navigate_grade_and_respect_guards |
| U3.3 | Quiz keys | P8 | u3_3_quiz_keys_select_submit_advance_navigate_and_respect_guards |
| U3.4 | Map keys | P10 | u3_4_map_keys_move_between_concepts_without_wrapping_and_respect_guards |
| U3.5 | Composer keys | P9 | u3_5_composer_keys_switch_mode_drive_the_slash_list_and_hold_enter |
| U3.6.1 | Range box Enter and Esc | P7 | u3_6_1_range_box_enter_moves_on_then_confirms_and_esc_cancels |
| U3.6.2 | Add class Enter and Esc | P5 | u3_6_2_add_class_enter_creates_and_esc_closes |
| U3.6.3 | Rename lecture dialog Enter | P6 | rename-lecture, u3_6_3_enter_in_rename_saves |
| U3.6.4 | Log handle ↑ and ↓ (Shift for bigger steps) | P4 | log_handle_arrow_steps_match_u3_6_4 |
| U3.6.5 | Base URL Enter | P11 | pending |
| U3.6.6 | Search arrows, Enter and Esc | P4 | search_palette_debounces_groups_navigates_and_opens_target_route |
| U3.6.7 | Dialogs Esc | P5 | u3_6_7_dialogs_close_on_esc |
| U3.6.8 | Rename chat dialog Enter | P9 | ask-rename, u2_22_chats_are_renamed_deleted_and_hidden |
| U5.1 | Job events | P7 | u5_1_job_lines_reach_the_log_and_events_open_dialogs |
| U5.2.1 | Flashcards start after an Update that succeeds, when flashcards are on | P3 | flashcards_and_then_the_quiz_follow_an_update_with_no_window |
| U5.2.2 | The quiz starts once the flashcards job succeeded, or at once when flashcards are off, and not twice | P3 | the_quiz_is_made_at_once_when_flashcards_is_off, flashcards_the_user_queued_are_not_started_again_and_the_quiz_waits_for_them, a_quiz_of_the_class_that_is_waiting_is_not_started_again |
| U5.2.3 | Nothing starts when both are off, the Update failed or no model is chosen | P3 | neither_is_made_when_neither_is_on_or_the_update_failed_or_no_model_is_chosen |
| U5.2.4 | A failed or cancelled flashcards job starts no quiz, and the log says so | P3 | a_failed_or_cancelled_flashcards_job_starts_no_quiz_and_says_so_in_the_log_and_to_the_app |
| U5.2.5 | A handler past its limit is given up with the "took too long" line | P3 | a_follow_up_past_the_limit_is_given_up_once_the_next_event_goes_on_and_the_late_one_starts_nothing |
| U5.2.6 | A follow-up that fails tells the app its text, and the log file only its kind | P3 | a_follow_up_that_fails_gives_the_app_its_text_and_the_log_file_only_its_kind |
| U5.2.7 | A viewer gets no follow-up and no sign-in check | P3 | a_viewer_gets_no_follow_up_and_no_sign_in_check_and_the_owner_of_the_same_library_does |
| U5.3.1 | A report of the active library's files starts an Update for each class with rows, when watching and auto-update are on | P3 | a_watch_report_starts_an_update_for_each_class_with_rows_when_auto_update_is_on, a_report_needs_watch_enabled_and_an_import_does_not |
| U5.3.2 | With auto-update off the review opens and nothing starts | P3 | with_auto_update_off_each_class_with_rows_gets_a_review_and_nothing_starts |
| U5.3.3 | Rows that need a choice are held back for the review, the others start | P3 | rows_that_need_a_choice_go_to_the_review_and_the_others_start, only_rows_that_need_a_choice_open_the_review_and_start_nothing |
| U5.3.4 | After Add files the import asks for a plan and starts the Update as a manual one | P3 | an_import_starts_the_update_with_the_manual_trigger |
| U5.3.5 | An import with nothing to do says "Nothing to process" | P3 | nothing_pending_starts_nothing_and_only_an_import_says_so |
| U5.3.6 | Files Core moved itself start no plan inside the window around the move | P3 | a_report_inside_the_window_of_a_move_starts_no_plan_and_still_reaches_the_sink, a_report_after_the_window_has_ended_is_planned |
| U5.3.7 | With no model chosen the whole plan goes to the review and nothing starts | P3 | no_model_sends_the_whole_plan_to_the_review_and_says_nothing_of_it |
| U5.3.8 | Work the library owes counts as work to start, while the rows that need a choice go to the review | P3 | work_that_is_owed_counts_as_something_to_start_while_the_rows_go_to_the_review |
| U5.3.9 | A viewer gets no plan, job or review | P3 | a_viewer_gets_no_plan_no_job_and_no_review_and_the_owner_of_the_same_library_does |
| U5.3.10 | The activity log says "Folder watch detected N file(s) to process." after a report and "Added files. N file(s) to process." after an import | P3 | a_watch_report_starts_an_update_for_each_class_with_rows_when_auto_update_is_on, an_import_starts_the_update_with_the_manual_trigger |
| U5.3.11 | A plan that fails says "Watch plan failed:" after a report and "Plan failed:" after an import in the activity log, and the log file only its kind | P3 | a_plan_that_fails_says_so_in_the_activity_log_and_only_its_kind_in_the_log_file, a_plan_that_fails_after_an_import_says_plan_failed_in_the_activity_log |
| U5.4.1 | The active library is named once when Core starts, and a viewer is not asked | P3 | the_active_library_is_named_once_when_core_starts_and_an_empty_answer_says_nothing, a_viewer_is_not_asked_and_is_told_nothing_when_core_starts_or_a_job_has_run |
| U5.4.2 | A library is named again when a job ran in it and it is idle | P3 | a_library_is_named_again_when_a_job_ran_in_it_and_it_is_idle_and_not_for_its_own_commands, a_library_is_named_the_first_time_it_is_the_active_one_and_not_again_when_it_is_active_again |
| U5.4.3 | A busy library gets one more try after the pause | P3 | a_busy_library_is_told_on_the_first_try_and_on_the_one_retry_and_asked_no_more, a_busy_first_try_is_made_again_after_the_pause_and_names_what_it_finds |
| U5.4.4 | What was named and what failed reach the app in one event | P3 | what_was_named_and_what_failed_are_sent_in_one_event, a_call_that_failed_sends_its_text_as_the_one_failure_and_no_moves |
| U5.4.5 | A library is asked one naming call at a time, and a job that ends while one is out asks once more when it returns | P3 | a_call_that_is_out_is_not_doubled_and_an_edge_meanwhile_asks_when_it_returns, only_a_job_arms_the_edge_from_busy_to_idle |
| U5.4.6 | A call that a sync kept out is asked again when the hold ends, and not when a command's own busy period ends | P3 | a_call_that_was_kept_out_by_a_sync_asks_again_when_the_hold_ends_and_not_for_a_command |
| U5.4.7 | A naming call keeps the watch window only when it moved a file | P3 | an_auto_name_that_moved_nothing_takes_its_own_window_back |
| U5.5 | Job-finished refresh | P5 | u5_5_job_finished_refreshes_only_owning_library_today, o4_core_backend_job_finished_in_library_a_refreshes_only_a_today |
| U5.6 | The chat runner | P9 | u5_6_the_runner_checks_sign_in_and_model_makes_the_thread_and_streams, u5_6_a_thread_made_for_a_line_that_fails_is_removed, core_backend_scratch_library_answers_a_question |
| U5.7 | The grade queue | P8 | u5_7_grade_queue_unsaved_badge_retry_drop_toast_and_today_refresh |
| U5.8.1 | The provider is the library's override, else the shared library's, else the settings', with the model that goes with it | P3 | the_choice_is_the_override_then_the_librarys_provider_then_the_settings_each_missing_empty_or_unreadable, with_no_provider_a_job_runs_with_the_override_then_the_librarys_provider_then_the_settings_after_a_check, the_provider_goes_with_the_model_of_that_provider_and_never_the_settings_model |
| U5.8.2 | An Update or a study job checks sign-in first, and a signed-out provider fails it with the signed-out text | P3 | a_provider_that_is_signed_out_or_whose_check_failed_starts_nothing_and_fails_as_auth_with_v063s_text |
| U5.8.3 | A chat checks sign-in first, and a signed-out provider fails it with the signed-out text, which the log also holds | P3 | a_provider_that_is_signed_out_is_auth_with_v063s_text_and_the_place_is_free_after, a_chat_for_a_signed_out_provider_fails_as_auth_and_the_log_says_the_signed_out_text |
| U5.8.4 | A study plan checks sign-in first, and a signed-out provider fails it with the signed-out text | P3 | a_study_plan_for_a_signed_out_provider_fails_as_auth_and_asks_the_worker_nothing |
| U5.8.5 | A follow-up or an auto-update checks sign-in first, and says the signed-out text in the log | P3 | a_provider_that_is_signed_out_starts_nothing_and_says_v063s_text_to_the_app_and_the_log, a_provider_that_is_signed_out_sends_the_whole_plan_to_the_review_with_the_waiting_line |
| U5.9 | Library switching | P5 | u5_9_library_switch_serializes_flushes_resets_jobs_and_warns_on_watch_error |
