from __future__ import annotations

from pathlib import Path

from docx import Document

from arbor_worker.prepare import PrepareError


def extract_docx_text(source: Path) -> str:
    doc = Document(str(source))
    parts: list[str] = []
    for para in doc.paragraphs:
        text = para.text.strip()
        if text:
            parts.append(text)
    return "\n\n".join(parts)


def docx_pages(text: str) -> list[str]:
    """The pages of a docx's text: its blank-line blocks, which fingerprints and windows share."""
    return [c for c in text.split("\n\n") if c.strip()] or [text]


def docx_page_count(source: Path) -> int:
    text = extract_docx_text(source)
    if not text.strip():
        return 1
    return max(1, len(docx_pages(text)))
