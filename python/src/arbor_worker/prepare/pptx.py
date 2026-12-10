from __future__ import annotations

import shutil
import subprocess
import tempfile
from pathlib import Path

from pptx import Presentation

from arbor_worker.prepare import PrepareError


class LibreOfficeMissing(PrepareError):
    """No soffice to render slides with: a caller that can read the slides' text may go on."""


def slide_texts(source: Path) -> list[str]:
    """The text of each slide, in order (empty for a slide with none): the fingerprinted pages."""
    slides: list[str] = []
    for slide in Presentation(str(source)).slides:
        chunks: list[str] = []
        for shape in slide.shapes:
            if shape.has_text_frame:
                for para in shape.text_frame.paragraphs:
                    line = "".join(run.text for run in para.runs)
                    if line.strip():
                        chunks.append(line)
        slides.append("\n".join(chunks))
    return slides


def extract_pptx_text(source: Path) -> str:
    prs = Presentation(str(source))
    chunks: list[str] = []
    for slide in prs.slides:
        for shape in slide.shapes:
            if shape.has_text_frame:
                for para in shape.text_frame.paragraphs:
                    line = "".join(run.text for run in para.runs)
                    if line.strip():
                        chunks.append(line)
    return "\n".join(chunks)


def find_soffice(which=shutil.which) -> str | None:
    return which("soffice") or which("libreoffice")


def slide_count(source: Path) -> int:
    return len(Presentation(str(source)).slides)


# A slide's `show` attribute is an xsd:boolean: both spellings of false hide the slide.
_HIDDEN_SHOW_VALUES = {"0", "false"}


def _unhidden_copy(source: Path, into: Path) -> Path | None:
    """A copy of the deck with every slide shown, or None when no slide is hidden.

    LibreOffice leaves a hidden slide out of its PDF, so every page after it would be one
    slide off; page N of the render must be slide N.
    """
    prs = Presentation(str(source))
    hidden = [
        slide._element
        for slide in prs.slides
        if (slide._element.get("show") or "").strip() in _HIDDEN_SHOW_VALUES
    ]
    if not hidden:
        return None
    for element in hidden:
        del element.attrib["show"]
    copy = into / source.name
    prs.save(str(copy))
    return copy


def convert_pptx_to_pdf(source: Path, out_dir: Path, runner=subprocess.run, which=shutil.which) -> Path:
    soffice = find_soffice(which)
    if soffice is None:
        raise LibreOfficeMissing(
            "PPTX has insufficient text and LibreOffice (soffice) is not installed for "
            "image fallback. Re-export the slides as PDF, or install LibreOffice."
        )
    pdf = out_dir / (source.stem + ".pdf")
    pdf.unlink(missing_ok=True)  # a PDF an earlier conversion left is not this one's output
    with tempfile.TemporaryDirectory() as scratch:
        deck = _unhidden_copy(source, Path(scratch)) or source
        proc = runner(
            [soffice, "--headless", "--convert-to", "pdf", "--outdir", str(out_dir), str(deck)],
            capture_output=True,
            text=True,
        )
    if proc.returncode != 0:
        raise PrepareError(f"LibreOffice conversion failed: {(proc.stderr or '').strip()}")
    if not pdf.is_file():
        raise PrepareError("LibreOffice did not produce a PDF")
    return pdf
