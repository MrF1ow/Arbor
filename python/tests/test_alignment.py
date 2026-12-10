from arbor_worker.alignment import PageRange, align_fingerprints, match_old_pages


def test_identical_sequences_have_no_dirty_ranges():
    stored = ["a", "b", "c"]
    result = align_fingerprints(stored, ["a", "b", "c"])
    assert result.status == "identical"
    assert result.suggested_ranges == []
    assert result.matched_fraction == 1.0


def test_clean_append_suggests_new_tail_range():
    stored = ["a", "b", "c"]
    current = ["a", "b", "c", "d", "e"]
    result = align_fingerprints(stored, current)
    assert result.status == "clean_append"
    assert result.suggested_ranges == [PageRange(4, 5)]
    assert result.matched_fraction == 1.0


def test_mid_insert_marks_inserted_pages_dirty():
    stored = ["a", "b", "c", "d"]
    current = ["a", "b", "x", "y", "c", "d"]
    result = align_fingerprints(stored, current)
    assert result.status == "changed"
    assert result.suggested_ranges == [PageRange(3, 4)]
    assert result.matched_fraction == 1.0


def test_mid_edit_marks_changed_page_dirty():
    stored = ["a", "b", "c", "d", "e"]
    current = ["a", "b", "x", "d", "e"]
    result = align_fingerprints(stored, current)
    assert result.status == "changed"
    assert result.suggested_ranges == [PageRange(3, 3)]
    assert result.matched_fraction == 0.8


def test_duplicate_heavy_alignment_is_ambiguous():
    stored = ["a", "b", "a"]
    current = ["a", "a", "b", "a"]
    result = align_fingerprints(stored, current)
    assert result.status == "ambiguous"
    assert result.suggested_ranges == []
    assert result.matched_fraction == 1.0


def test_low_match_fraction_is_ambiguous():
    stored = ["a", "b", "c", "d", "e"]
    current = ["v", "w", "x", "y", "z"]
    result = align_fingerprints(stored, current)
    assert result.status == "ambiguous"
    assert result.suggested_ranges == []
    assert result.matched_fraction == 0.0


def test_old_pages_in_place_when_nothing_moved():
    match = match_old_pages(["a", "b", "c"], ["a", "b", "c", "d"])
    assert (match.digested, match.inside, match.in_place) == (3, 3, 3)
    assert match.found_in_order is True


def test_old_pages_that_were_never_digested_are_not_counted():
    stored = ["a", "", "c", "", "e"]
    match = match_old_pages(stored, ["a", "x", "c", "y", "e"])
    assert (match.digested, match.inside, match.in_place) == (3, 3, 3)
    assert match.found_in_order is True


def test_stored_list_shorter_than_the_file_leaves_the_tail_undigested():
    match = match_old_pages(["a", "b"], ["a", "b", "c", "d"])
    assert match.digested == 2


def test_insert_in_the_middle_moves_pages_but_finds_them_in_order():
    stored = ["a", "b", "c", "d", "e"]
    match = match_old_pages(stored, ["a", "b", "x", "c", "d", "e"])
    assert match.digested == 5
    assert match.in_place == 2
    assert match.found_in_order is True


def test_pages_cut_from_the_end_are_not_inside_the_new_file():
    stored = ["a", "b", "c", "d", "e"]
    match = match_old_pages(stored, ["a", "b", "c"])
    assert (match.digested, match.inside, match.in_place) == (5, 3, 3)
    assert match.found_in_order is False


def test_digested_pages_all_past_the_new_end_are_not_inside():
    stored = ["", "", "", "d", "e"]
    match = match_old_pages(stored, ["a", "b", "c"])
    assert (match.digested, match.inside, match.in_place) == (2, 0, 0)


def test_unrelated_file_finds_nothing():
    match = match_old_pages(["a", "b", "c"], ["x", "y", "z"])
    assert (match.in_place, match.found_in_order) == (0, False)


def test_ambiguous_alignment_is_not_found():
    match = match_old_pages(["a", "b", "a"], ["a", "a", "b", "a"])
    assert match.found_in_order is False


def test_nothing_digested_finds_nothing():
    match = match_old_pages(["", "", ""], ["a", "b", "c"])
    assert (match.digested, match.inside, match.in_place) == (0, 0, 0)
    assert match.found_in_order is False


def test_ignored_fingerprints_count_as_never_digested_and_never_match():
    # C33: the hash of "no text" is on every picture-only slide; it says nothing about one.
    blank = "blank"
    stored = ["a", blank, blank, blank, blank]
    current = ["b", blank, blank, blank, blank]
    assert (match_old_pages(stored, current).digested, match_old_pages(stored, current).in_place) == (5, 4)
    match = match_old_pages(stored, current, ignore={blank})
    assert (match.digested, match.inside, match.in_place) == (1, 1, 0)
    assert match.found_in_order is False


def test_only_ignored_fingerprints_leave_nothing_digested():
    match = match_old_pages(["blank", "blank"], ["blank", "blank", "x"], ignore={"blank"})
    assert (match.digested, match.inside, match.in_place) == (0, 0, 0)
    assert match.found_in_order is False
