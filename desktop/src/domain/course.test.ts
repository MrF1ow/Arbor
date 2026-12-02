import { describe, expect, it } from "vitest";

import { courseDisplayName, libraryNameForRoot } from "~/domain/course";

describe("courseDisplayName", () => {
  it("capitalises each hyphen part of a slug", () => {
    expect(courseDisplayName("cell-biology")).toBe("Cell Biology");
    expect(courseDisplayName("organic-chemistry-ii")).toBe("Organic Chemistry II");
    expect(courseDisplayName("history-ii")).toBe("History II");
  });

  it("keeps a typed name as typed", () => {
    expect(courseDisplayName("Cell Biology")).toBe("Cell Biology");
    expect(courseDisplayName("BIOL 2410")).toBe("BIOL 2410");
    expect(courseDisplayName("iOS Development")).toBe("iOS Development");
    expect(courseDisplayName("eBay Strategy")).toBe("eBay Strategy");
    expect(courseDisplayName("Pre-Med Biology")).toBe("Pre-Med Biology");
    expect(courseDisplayName("Chem 101 - Fall")).toBe("Chem 101 - Fall");
    expect(courseDisplayName("intro to AI")).toBe("intro to AI");
  });

  it("turns only a slug-like folder name into words", () => {
    expect(courseDisplayName("intro_to_ai")).toBe("Intro To Ai");
    expect(courseDisplayName("biology")).toBe("Biology");
    expect(courseDisplayName("pre-med")).toBe("Pre Med");
  });
});

describe("libraryNameForRoot", () => {
  const roots = [
    { path: "/k/fall", name: "Fall", kind: "personal" as const },
    { path: "/a/notes", name: "Notes", kind: "personal" as const },
    { path: "/b/notes", name: "Notes", kind: "personal" as const },
  ];

  it("names a listed library by its name", () => {
    expect(libraryNameForRoot("/k/fall", roots)).toBe("Fall");
  });

  it("tells same-named libraries apart by their parent folder", () => {
    expect(libraryNameForRoot("/a/notes", roots)).toBe("Notes (a)");
    expect(libraryNameForRoot("/b/notes", roots)).toBe("Notes (b)");
  });

  it("falls back to the folder name for a library that is not listed", () => {
    expect(libraryNameForRoot("/elsewhere/Study Group/", roots)).toBe("Study Group");
  });
});
