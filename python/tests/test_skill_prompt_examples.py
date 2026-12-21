from __future__ import annotations

import json

import pytest

from arbor_worker.skills import SKILLS


@pytest.mark.parametrize("name", ["flashcards", "quiz", "concepts", "diagrams"])
def test_prompt_example_passes_the_skills_own_validator(name: str):
    skill = SKILLS[name]
    prompt = skill.build_prompt(course="Biology", digest_text="notes")
    example = prompt.split("Example:\n", 1)[1].split("\n", 1)[0]
    assert skill.validate(json.loads(example)).course == "Biology"
