//! Executable behavior specifications. Each test creates real source files and
//! exercises the public library; CLI scenarios use the compiled executable.
use linkrange::*;
use std::{fs, process::Command};

struct Fixture {
    temp: tempfile::TempDir,
}
impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir(temp.path().join("source")).unwrap();
        Self { temp }
    }
    fn root(&self) -> std::path::PathBuf {
        self.temp.path().join("source")
    }
    fn write(&self, path: &str, content: impl AsRef<[u8]>) {
        let path = self.root().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
    fn request(&self, starts: &[&str], outlinks: u32, inlinks: u32) -> Request {
        Request {
            sources: vec![Source {
                name: "source".into(),
                directory: self.root(),
                aliases: Vec::new(),
            }],
            index: IndexOptions {
                cache_directory: Some(self.temp.path().join("cache")),
                ..Default::default()
            },
            query: Query {
                starts: starts
                    .iter()
                    .map(|path| Start {
                        path: locator(path),
                        depths: None,
                    })
                    .collect(),
                depths: Depths { outlinks, inlinks },
                ..Default::default()
            },
        }
    }
}
fn locator(path: &str) -> String {
    source_locator("source", path)
}
fn paths(response: &Response) -> Vec<String> {
    response
        .nodes
        .iter()
        .map(|node| {
            let (source, path) = parse_source_locator(&node.file.path).unwrap();
            assert_eq!(source, "source");
            path
        })
        .collect()
}
fn node<'a>(response: &'a Response, path: &str) -> &'a Node {
    response
        .nodes
        .iter()
        .find(|n| n.file.path == locator(path))
        .unwrap()
}
fn field(key: &str) -> FrontmatterField {
    FrontmatterField {
        key: key.into(),
        substring: None,
    }
}

#[test]
fn json_and_plain_text_are_linked_terminal_assets_with_their_original_formats() {
    let f = Fixture::new();
    f.write(
        "index.html",
        r#"<a href="data/settings.json">Data</a><a href="data/notes.txt">Text</a><a href="data/legacy.txt">Legacy bytes</a>"#,
    );
    f.write(
        "data/settings.json",
        r#"{"message":"[[Hidden]]","markup":"<a href='Beyond.md'>link</a>"}"#,
    );
    f.write(
        "data/notes.txt",
        "[[Hidden]]\n[do not traverse](Beyond.md)\r\n",
    );
    f.write("data/legacy.txt", [0xff, 0x00, 0x80]);
    f.write("Hidden.md", "hidden");
    f.write("Beyond.md", "beyond");
    let response = query(&f.request(&["index.html"], 5, 0)).unwrap();
    assert_eq!(
        paths(&response),
        [
            "data/legacy.txt",
            "data/notes.txt",
            "data/settings.json",
            "index.html"
        ]
    );
    assert_eq!(node(&response, "data/settings.json").file.format, "json");
    assert_eq!(node(&response, "data/notes.txt").file.format, "txt");
    let folder = query(&f.request(&["data"], 5, 0)).unwrap();
    assert_eq!(
        paths(&folder),
        ["data/legacy.txt", "data/notes.txt", "data/settings.json"]
    );
}

#[test]
fn every_hop_consumes_both_budgets_for_files_folders_and_mixed_starts() {
    // Given one outbound hop uses the last incoming allowance.
    let f = Fixture::new();
    f.write("folder/A.md", "[[B]]");
    f.write("B.md", "");
    f.write("Incoming.md", "[[B]]");
    for starts in [
        &["folder/A.md"][..],
        &["folder"][..],
        &["folder", "folder/A.md"][..],
    ] {
        // When the same graph is requested through each supported start form.
        let response = query(&f.request(starts, 3, 1)).unwrap();
        // Then incoming traversal is not revived at B.
        assert_eq!(paths(&response), ["B.md", "folder/A.md"]);
        assert_eq!(node(&response, "B.md").remaining_inlinks, 0);
        assert_eq!(node(&response, "B.md").remaining_outlinks, 2);
    }
    let f = Fixture::new();
    f.write("A.md", "");
    f.write("B.md", "[[A]]");
    f.write("C.md", "[[B]]");
    assert_eq!(
        paths(&query(&f.request(&["A.md"], 1, 3)).unwrap()),
        ["A.md", "B.md"],
        "Incoming hops also consume outgoing depth"
    );
}

#[test]
fn frontier_ignores_both_expansive_and_restrictive_overrides_and_remains_capped() {
    // Given A -> B -> C -> D -> E and an incoming link to C.
    let f = Fixture::new();
    for (path, text) in [
        ("A", "[[B]]"),
        ("B", "[[C]]"),
        ("C", "[[D]]"),
        ("D", "[[E]]"),
        ("E", ""),
        ("Incoming", "[[C]]"),
    ] {
        f.write(&format!("{path}.md"), text);
    }
    for override_depth in [0, 100] {
        let mut request = f.request(&["A.md"], 1, 0);
        request.query.frontier_depth = 2;
        request.query.rules.push(Rule {
            path: locator("C.md"),
            outlinks: Some(override_depth),
            inlinks: Some(100),
            ..Default::default()
        });
        // When two frontier hops encounter the override.
        let response = query(&request).unwrap();
        // Then C and D are frontier, E is beyond the cap, and incoming stays exhausted.
        assert_eq!(paths(&response), ["A.md", "B.md", "C.md", "D.md"]);
        assert_eq!(node(&response, "C.md").inclusion, Inclusion::Frontier);
        assert_eq!(node(&response, "D.md").remaining_outlinks, -2);
        assert_eq!(node(&response, "C.md").remaining_inlinks, 0);
        request.query.frontier_depth = 0;
        assert_eq!(paths(&query(&request).unwrap()), ["A.md", "B.md"]);
    }
}

#[test]
fn stop_includes_a_node_exclude_omits_it_and_independent_routes_remain_valid() {
    let f = Fixture::new();
    f.write("A.md", "[[B]] [[D]]");
    f.write("B.md", "[[C]]");
    f.write("C.md", "");
    f.write("D.md", "[[C]]");
    let mut request = f.request(&["A.md"], 3, 0);
    request.query.rules.push(Rule {
        path: locator("B.md"),
        stop: true,
        ..Default::default()
    });
    assert_eq!(
        paths(&query(&request).unwrap()),
        ["A.md", "B.md", "C.md", "D.md"]
    );
    request.query.rules[0].exclude = true;
    let response = query(&request).unwrap();
    assert_eq!(paths(&response), ["A.md", "C.md", "D.md"]);
    assert_eq!(
        node(&response, "C.md").route,
        ["A.md", "D.md", "C.md"].map(locator)
    );
    f.write("A.md", "[[B]]");
    request.query.rules[0].exclude = false;
    assert_eq!(paths(&query(&request).unwrap()), ["A.md", "B.md"]);
}

#[test]
fn boundary_embeds_are_terminal_and_only_selected_types_get_the_exception() {
    let f = Fixture::new();
    f.write("A.md", "![[image.svg]] [[linked.svg]] ![[page.md]]");
    f.write("image.svg", "<svg><a href='Beyond.md'/></svg>");
    f.write("linked.svg", "");
    f.write("page.md", "[[Beyond]]");
    f.write("Beyond.md", "");
    let mut request = f.request(&["A.md"], 0, 0);
    request.query.boundary_embed_types = vec!["svg".into()];
    let response = query(&request).unwrap();
    assert_eq!(paths(&response), ["A.md", "image.svg"]);
    assert_eq!(
        node(&response, "image.svg").inclusion,
        Inclusion::EmbeddedAsset
    );
    request.query.rules.push(Rule {
        path: locator("image.svg"),
        outlinks: Some(100),
        ..Default::default()
    });
    assert_eq!(paths(&query(&request).unwrap()), ["A.md", "image.svg"]);
}

#[test]
fn html_boundary_embeds_are_included_without_following_hyperlinks_or_recursive_embeds() {
    let f = Fixture::new();
    // Given local assets, an embedded document with its own links, and ordinary hyperlinks.
    f.write(
        "page.html",
        r#"
        <link rel="stylesheet" href="style.css">
        <script src="script.js"></script>
        <img src="image.webp">
        <iframe src="embedded.html"></iframe>
        <object data="document.pdf"></object>
        <a href="linked.html">ordinary page</a><a href="linked.webp">ordinary image</a>
    "#,
    );
    f.write(
        "embedded.html",
        "<img src='nested.png'><a href='Beyond.md'>Beyond</a>",
    );
    for path in [
        "style.css",
        "script.js",
        "image.webp",
        "document.pdf",
        "linked.html",
        "linked.webp",
        "nested.png",
        "Beyond.md",
    ] {
        f.write(path, "");
    }
    let mut request = f.request(&["page.html"], 0, 0);
    assert_eq!(paths(&query(&request).unwrap()), ["page.html"]);
    // When HTML sources are opted into the direct-embed exception.
    request.query.boundary_embed_source_types = vec!["html".into()];
    request.query.rules.push(Rule {
        path: locator("embedded.html"),
        outlinks: Some(100),
        ..Default::default()
    });
    let response = query(&request).unwrap();
    // Then every direct embed crosses the boundary, but neither recursion nor overrides expand it.
    assert_eq!(
        paths(&response),
        [
            "document.pdf",
            "embedded.html",
            "image.webp",
            "page.html",
            "script.js",
            "style.css"
        ]
    );
    for path in [
        "document.pdf",
        "embedded.html",
        "image.webp",
        "script.js",
        "style.css",
    ] {
        assert_eq!(node(&response, path).inclusion, Inclusion::EmbeddedAsset);
        assert_eq!(node(&response, path).remaining_outlinks, -1);
    }
    // The CLI exposes the same opt-in rule.
    let output = Command::new(env!("CARGO_BIN_EXE_linkrange"))
        .args(["query", "--source"])
        .arg(format!("source={}", f.root().display()))
        .args([
            "--start",
            "source://source/page.html",
            "--outlinks",
            "0",
            "--boundary-embed-source-type",
            "html",
            "--no-cache",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let cli: Response = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(paths(&cli), paths(&response));
    // Exclusions and stopping at the source still take priority over the exception.
    request.query.rules.push(Rule {
        path: locator("document.pdf"),
        exclude: true,
        ..Default::default()
    });
    assert!(!paths(&query(&request).unwrap()).contains(&"document.pdf".to_string()));
    request.query.rules.push(Rule {
        path: locator("page.html"),
        stop: true,
        ..Default::default()
    });
    assert_eq!(paths(&query(&request).unwrap()), ["page.html"]);
    // Source-format opt-in doesn't broaden the caller's Markdown embedding policy.
    f.write("note.md", "![[embedded.html]] ![[image.webp]]");
    request.query.starts[0].path = locator("note.md");
    assert_eq!(paths(&query(&request).unwrap()), ["note.md"]);
}

#[test]
fn query_scoped_resolution_and_adjacency_include_outside_neighbors_without_admitting_them() {
    let f = Fixture::new();
    f.write("A.md", "[[B]] [[Missing]]");
    f.write("B.md", "");
    f.write("Outside.md", "[[A]]");
    f.write("Unrelated.md", "");
    let mut request = f.request(&["A.md"], 0, 0);
    request.query.adjacency = true;
    let response = query(&request).unwrap();
    assert_eq!(paths(&response), ["A.md"]);
    assert_eq!(
        response.adjacency[&locator("A.md")].inlinks,
        [locator("Outside.md")]
    );
    assert_eq!(
        response.adjacency[&locator("A.md")].outlinks,
        [locator("B.md")]
    );
    assert_eq!(response.links_by_source.len(), 1);
    assert_eq!(
        response.links_by_source[&locator("A.md")][0]
            .target
            .as_deref(),
        Some(locator("B.md").as_str())
    );
    assert_eq!(response.links_by_source[&locator("A.md")][1].target, None);
    assert!(response.edges.is_empty());
}

#[test]
fn wikilink_resolution_preserves_root_folder_shortest_and_lexical_precedence() {
    let f = Fixture::new();
    f.write("nested/A.md", "[[Idea|display]]");
    for name in [
        "Idea.md",
        "nested/Idea.md",
        "aaa/Idea.md",
        "zzz/Idea.md",
        "deep/deeper/Idea.md",
    ] {
        f.write(name, "");
    }
    let mut request = f.request(&["nested/A.md"], 1, 0);
    request.query.explain_resolution = true;
    for (remove, expected, reason) in [
        (None, "Idea.md", "sourceRoot"),
        (Some("Idea.md"), "nested/Idea.md", "sourceFolder"),
        (Some("nested/Idea.md"), "aaa/Idea.md", "shortestPath"),
        (Some("aaa/Idea.md"), "zzz/Idea.md", "shortestPath"),
    ] {
        if let Some(path) = remove {
            fs::remove_file(f.root().join(path)).unwrap();
        }
        let response = query(&request).unwrap();
        let link = &response.links_by_source[&locator("nested/A.md")][0];
        assert_eq!(link.target.as_deref(), Some(locator(expected).as_str()));
        assert_eq!(link.link_parsed_alias.as_deref(), Some("display"));
        assert_eq!(link.resolution.as_ref().unwrap().reason, reason);
        let expected_candidates: Vec<_> = [
            "Idea.md",
            "nested/Idea.md",
            "aaa/Idea.md",
            "zzz/Idea.md",
            "deep/deeper/Idea.md",
        ]
        .into_iter()
        .filter(|path| f.root().join(path).exists())
        .map(locator)
        .collect();
        assert_eq!(
            link.resolution.as_ref().unwrap().candidates,
            expected_candidates
        );
    }
}

#[test]
fn ambiguous_wikilinks_follow_obsidians_folder_then_shortest_path_order() {
    // Obsidian's MetadataCache.getLinkpathDest (1.14): after an exact path
    // from the root, candidates inside the linking note's folder (at any
    // depth) come first, then the rest; each group shortest path first.
    let f = Fixture::new();
    f.write("nested/A.md", "[[Idea]]\n\n[[Plan]]\n\n[[sub/Topic]]\n");
    for name in [
        // Inside the linking note's folder, though deeper than other/.
        "nested/deep/Idea.md",
        "other/Idea.md",
        // A long folder name at depth 1 against a short path at depth 2.
        "aaaaaaaaaaaa/Plan.md",
        "b/c/Plan.md",
        // Suffix matches for an explicit directory: the one inside the
        // linking note's folder wins over a shorter one elsewhere.
        "nested/far/below/sub/Topic.md",
        "x/sub/Topic.md",
    ] {
        f.write(name, "");
    }
    let response = query(&f.request(&["nested/A.md"], 1, 0)).unwrap();
    let targets: Vec<_> = response.links_by_source[&locator("nested/A.md")]
        .iter()
        .map(|link| link.target.clone())
        .collect();
    assert_eq!(
        targets,
        [
            Some(locator("nested/deep/Idea.md")),
            Some(locator("b/c/Plan.md")),
            Some(locator("nested/far/below/sub/Topic.md")),
        ]
    );
}

/// A one-page PDF whose link annotations go to `uris` and, with `S /GoToR`,
/// to the file `other`, saved as most tools write PDFs today: its objects
/// compressed into object streams.
fn pdf_with_links(uris: &[&str], other: &str) -> Vec<u8> {
    use lopdf::{dictionary, Document, Object, SaveOptions};
    let mut doc = Document::with_version("1.5");
    let pages_id = doc.new_object_id();
    let rect = || vec![0.into(), 0.into(), 10.into(), 10.into()];
    let mut annots: Vec<Object> = uris
        .iter()
        .map(|uri| {
            doc.add_object(dictionary! {
                "Type" => "Annot", "Subtype" => "Link", "Rect" => rect(),
                "A" => dictionary! { "S" => "URI", "URI" => Object::string_literal(*uri) },
            })
            .into()
        })
        .collect();
    annots.push(
        doc.add_object(dictionary! {
            "Type" => "Annot", "Subtype" => "Link", "Rect" => rect(),
            "A" => dictionary! { "S" => "GoToR", "F" => Object::string_literal(other), "D" => vec![0.into()] },
        })
        .into(),
    );
    let page_id = doc.add_object(dictionary! {
        "Type" => "Page", "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()], "Annots" => annots,
    });
    doc.objects.insert(
        pages_id,
        Object::Dictionary(
            dictionary! { "Type" => "Pages", "Kids" => vec![page_id.into()], "Count" => 1 },
        ),
    );
    let catalog_id = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
    doc.trailer.set("Root", catalog_id);
    let mut bytes = Vec::new();
    doc.save_with_options(
        &mut bytes,
        SaveOptions::builder()
            .use_object_streams(true)
            .use_xref_streams(true)
            .build(),
    )
    .unwrap();
    bytes
}

#[test]
fn audio_video_and_pdfs_are_embedded_and_a_pdfs_links_are_part_of_the_graph() {
    // Obsidian embeds the audio, video, image, and PDF formats it lists (mp3,
    // mp4, avif, pdf among them). A PDF's link annotations are links from the
    // PDF, relative to it, as an HTML page's are; web addresses are not.
    let f = Fixture::new();
    f.write(
        "A.md",
        "![[tone.mp3]]\n\n![[clip.mp4]]\n\n![[photo.avif]]\n\n![[docs/doc.pdf#page=2&height=300]]\n",
    );
    f.write("tone.mp3", "");
    f.write("clip.mp4", "");
    f.write("photo.avif", "");
    f.write(
        "docs/doc.pdf",
        pdf_with_links(
            &["../notes/Target.md", "https://example.com/", "Missing.md"],
            "Other.pdf",
        ),
    );
    f.write("docs/Other.pdf", pdf_with_links(&[], "Missing.pdf"));
    f.write("notes/Target.md", "");
    let response = query(&f.request(&["A.md"], 2, 0)).unwrap();
    assert_eq!(
        paths(&response),
        [
            "A.md",
            "clip.mp4",
            "docs/Other.pdf",
            "docs/doc.pdf",
            "notes/Target.md",
            "photo.avif",
            "tone.mp3"
        ]
    );
    assert_eq!(node(&response, "tone.mp3").file.format, "mp3");
    assert_eq!(node(&response, "clip.mp4").file.format, "mp4");
    assert_eq!(node(&response, "photo.avif").file.format, "avif");
    let pdf_links: Vec<_> = response.links_by_source[&locator("docs/doc.pdf")]
        .iter()
        .map(|link| (link.target.clone(), link.is_embedded))
        .collect();
    assert_eq!(
        pdf_links,
        [
            (Some(locator("notes/Target.md")), false),
            (None, false),
            (Some(locator("docs/Other.pdf")), false),
        ]
    );
}

#[test]
fn wikilinks_with_an_extension_find_a_drawing_by_its_file_name_as_obsidian_does() {
    // Obsidian (MetadataCache.getLinkpathDest) looks a link with an extension
    // up by its file name, so `[[name.md]]` finds a drawing saved as
    // `name.md`, and `[[name.excalidraw.md]]` one saved under that name.
    let f = Fixture::new();
    f.write(
        "A.md",
        "[[Plain drawing.md]]\n\n[[Sketch.excalidraw.md]]\n\n[[Plain drawing.excalidraw]]\n",
    );
    let drawing = "---\nexcalidraw-plugin: parsed\n---\n";
    f.write("deep/Plain drawing.md", drawing);
    f.write("deep/Sketch.excalidraw.md", drawing);
    let response = query(&f.request(&["A.md"], 1, 0)).unwrap();
    let targets: Vec<_> = response.links_by_source[&locator("A.md")]
        .iter()
        .map(|link| link.target.clone())
        .collect();
    assert_eq!(
        targets,
        [
            Some(locator("deep/Plain drawing.md")),
            Some(locator("deep/Sketch.excalidraw.md")),
            None,
        ]
    );
}

#[test]
fn markdown_link_paths_resolve_as_obsidian_resolves_them() {
    // Obsidian (MetadataCache.getLinkpathDest) resolves a Markdown link's
    // path as it does a wikilink's: `./` and `../` from the linking note's
    // folder, `/` from the root, and anything else as an exact path from the
    // root, then by name, preferring the linking note's folder.
    let f = Fixture::new();
    f.write(
        "nested/A.md",
        "[r](Rootonly.md)\n\n[b](Both.md)\n\n[f](Far.md)\n\n[d](sub/Deep.md)\n\n[s](./Both.md)\n\n[u](../Rootonly.md)\n\n[a](/Far.md)\n",
    );
    for name in [
        "Rootonly.md",
        "Both.md",
        "nested/Both.md",
        "other/Far.md",
        "nested/sub/Deep.md",
    ] {
        f.write(name, "");
    }
    let response = query(&f.request(&["nested/A.md"], 1, 0)).unwrap();
    let targets: Vec<_> = response.links_by_source[&locator("nested/A.md")]
        .iter()
        .map(|link| link.target.clone())
        .collect();
    assert_eq!(
        targets,
        [
            Some(locator("Rootonly.md")),
            Some(locator("Both.md")),
            Some(locator("other/Far.md")),
            Some(locator("nested/sub/Deep.md")),
            Some(locator("nested/Both.md")),
            Some(locator("Rootonly.md")),
            None,
        ]
    );
}

#[test]
fn extensionless_wikilinks_find_only_a_file_named_with_md_as_obsidian_does() {
    // Obsidian (MetadataCache.getLinkpathDest) looks for `name.md` when a
    // link has no extension: a note, or a drawing saved as plain Markdown.
    let f = Fixture::new();
    f.write(
        "A.md",
        "[[Report]]\n\n[[Page]]\n\n[[Pic]]\n\n[[Sketch]]\n\n[[Sketch.excalidraw]]\n\n[[Plain drawing]]\n\n[[Report.pdf]]\n",
    );
    f.write("Report.pdf", "%PDF-1.4");
    f.write("Page.html", "<p>page</p>");
    f.write("Pic.png", "");
    let drawing = "---\nexcalidraw-plugin: parsed\n---\n";
    f.write("Sketch.excalidraw.md", drawing);
    f.write("Plain drawing.md", drawing);
    let response = query(&f.request(&["A.md"], 1, 0)).unwrap();
    let targets: Vec<_> = response.links_by_source[&locator("A.md")]
        .iter()
        .map(|link| link.target.clone())
        .collect();
    assert_eq!(
        targets,
        [
            None,
            None,
            None,
            None,
            Some(locator("Sketch.excalidraw.md")),
            Some(locator("Plain drawing.md")),
            Some(locator("Report.pdf")),
        ]
    );
}

#[test]
fn wikilinks_fall_back_to_frontmatter_aliases_as_obsidian_publish_does() {
    // Obsidian Publish's getLinkpathDest (1.14): when no file has the
    // link's name, a note whose `aliases` names it (in any letter case) is
    // the target; a link with folders falls back to its last segment.
    let f = Fixture::new();
    f.write(
        "A.md",
        "[[3 laws]]\n\n[[Plan]]\n\n[[Solo]]\n\n[[somewhere/3 Laws]]\n\n[[Shared]]\n\n[[Nobody]]\n",
    );
    f.write("physics/Newton.md", "---\naliases: [3 Laws, \" \"]\n---\n");
    // A file with the name wins over a note with it as an alias.
    f.write("Plan.md", "");
    f.write("Roadmap.md", "---\naliases:\n  - Plan\n---\n");
    // The key in any letter case; a single string is one alias.
    f.write("One.md", "---\nAliases: Solo\n---\n");
    // Two notes with one alias: the same order as two files with one name.
    f.write("deep/er/Shared one.md", "---\naliases: [Shared]\n---\n");
    f.write("Shared two.md", "---\naliases: [Shared]\n---\n");
    let mut request = f.request(&["A.md"], 1, 0);
    request.query.explain_resolution = true;
    let response = query(&request).unwrap();
    let links = &response.links_by_source[&locator("A.md")];
    let targets: Vec<_> = links.iter().map(|link| link.target.clone()).collect();
    assert_eq!(
        targets,
        [
            Some(locator("physics/Newton.md")),
            Some(locator("Plan.md")),
            Some(locator("One.md")),
            Some(locator("physics/Newton.md")),
            Some(locator("Shared two.md")),
            None,
        ]
    );
    assert_eq!(links[0].resolution.as_ref().unwrap().reason, "alias");
    assert!(links[0].link_resolved_by_alias);
    assert!(!links[1].link_resolved_by_alias);
}

#[test]
fn wikilinks_resolve_regardless_of_letter_case_and_unicode_normalization() {
    let f = Fixture::new();
    // "Café" is written once with a precomposed é (as most editors save it)
    // and once as e plus a combining accent (as some file systems and tools do).
    f.write("A.md", "[[readme]]\n\n[[Cafe\u{301}]]\n\n[[Idea]]\n");
    f.write("README.md", "");
    f.write("Caf\u{e9}.md", "");
    // An exact-case match anywhere wins over a match that differs only in case.
    f.write("idea.md", "");
    f.write("nested/Idea.md", "");
    let response = query(&f.request(&["A.md"], 1, 0)).unwrap();
    let targets: Vec<_> = response.links_by_source[&locator("A.md")]
        .iter()
        .map(|link| link.target.clone())
        .collect();
    assert_eq!(
        targets,
        [
            Some(locator("README.md")),
            Some(locator("Caf\u{e9}.md")),
            Some(locator("nested/Idea.md")),
        ]
    );
}

#[test]
fn html_svg_and_html_inside_markdown_classify_elements_and_ignore_comments_and_code() {
    let f = Fixture::new();
    f.write("A.md", "<img src='image.svg'>\n\n```html\n<img src='missing.png'>\n```\n\n<!-- <img src='missing.png'> -->\n\n[Page](page.html)");
    f.write(
        "image.svg",
        "<svg><image href='texture.png'/><a href='B.md'/></svg>",
    );
    f.write("B.md", "");
    f.write("texture.png", []);
    f.write("page.html","<!-- <a href='missing.md'> --> <a href='B.md'>B</a><script>const text = `<img src='missing.png'>`;</script><img src='texture.png'>");
    let response = query(&f.request(&["A.md"], 3, 0)).unwrap();
    assert_eq!(
        paths(&response),
        ["A.md", "B.md", "image.svg", "page.html", "texture.png"]
    );
    assert_eq!(response.links_by_source[&locator("A.md")].len(), 2);
    assert_eq!(response.links_by_source[&locator("page.html")].len(), 2);
    assert!(
        response.links_by_source[&locator("image.svg")]
            .iter()
            .find(|link| link.target.as_deref() == Some(locator("texture.png").as_str()))
            .unwrap()
            .is_embedded
    );
    assert!(
        !response.links_by_source[&locator("image.svg")]
            .iter()
            .find(|link| link.target.as_deref() == Some(locator("B.md").as_str()))
            .unwrap()
            .is_embedded
    );
}

#[test]
fn encoded_html_asset_urls_resolve_with_or_without_dot_slash_and_survive_cache_reuse() {
    let f = Fixture::new();
    for prefix in ["", "./"] {
        // Given the same stylesheet and deferred scripts with URL-encoded spaces.
        f.write(
            "site/page.html",
            format!(
                r#"
            <link rel="stylesheet" href="{prefix}change%20matrix.css">
            <script defer src="{prefix}change%20matrix.data.js"></script>
            <script defer src="{prefix}change%20matrix.js"></script>
        "#
            ),
        );
        let assets = [
            "change matrix.css",
            "change matrix.data.js",
            "change matrix.js",
        ];
        for asset in assets {
            f.write(&format!("site/{asset}"), "");
        }
        let mut request = f.request(&["site/page.html"], 1, 0);
        request.query.explain_resolution = true;
        // When queried from a freshly scanned index and then the persisted cache.
        for _ in 0..2 {
            let result = query(&request).unwrap();
            // Then all assets are included, retaining the original URL for rewriting.
            assert_eq!(
                paths(&result),
                [
                    "site/change matrix.css",
                    "site/change matrix.data.js",
                    "site/change matrix.js",
                    "site/page.html"
                ]
            );
            let links = &result.links_by_source[&locator("site/page.html")];
            assert_eq!(links.len(), 3);
            for asset in assets {
                let raw = format!("{prefix}{}", asset.replace(' ', "%20"));
                let link = links
                    .iter()
                    .find(|link| link.link_original_text == raw)
                    .unwrap();
                let target = format!("site/{asset}");
                assert_eq!(link.target.as_deref(), Some(locator(&target).as_str()));
                assert!(link.is_embedded);
                assert_eq!(link.resolution.as_ref().unwrap().reason, "relativePath");
            }
        }
        // The CLI exposes the same resolved graph.
        let output = Command::new(env!("CARGO_BIN_EXE_linkrange"))
            .args(["query", "--source"])
            .arg(format!("source={}", f.root().display()))
            .args(["--start", "source://source/site/page.html", "--no-cache"])
            .output()
            .unwrap();
        assert!(output.status.success());
        let result: Response = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(paths(&result).len(), 4);
    }
}

#[test]
fn url_paths_decode_once_after_separating_query_and_fragment_in_all_markup_formats() {
    let f = Fixture::new();
    let href = "../assets%20dir/caf%C3%A9%23%3F%2520+file.svg?v=1#section";
    let target = "assets dir/café#?%20+file.svg";
    f.write(target, "");
    for (source, content) in [
        ("pages/A.md", format!("[asset]({href})")),
        ("pages/B.md", format!("<img src='{href}'>")),
        ("pages/C.html", format!("<img src='{href}'>")),
        ("pages/D.svg", format!("<svg><image href='{href}'/></svg>")),
    ] {
        f.write(source, content);
        let result = query(&f.request(&[source], 1, 0)).unwrap();
        let link = &result.links_by_source[&locator(source)][0];
        assert_eq!(
            link.target.as_deref(),
            Some(locator(target).as_str()),
            "{source}"
        );
        assert_eq!(link.link_original_text, href);
        assert_eq!(link.link_parsed_anchor.as_deref(), Some("section"));
        assert!(paths(&result).contains(&target.to_string()));
    }
}

#[test]
fn standard_markdown_reference_links_are_resolved() {
    let f = Fixture::new();
    f.write("A.md", "[Page][id]\n\n[id]: B.md\n");
    f.write("B.md", "");
    assert_eq!(
        paths(&query(&f.request(&["A.md"], 1, 0)).unwrap()),
        ["A.md", "B.md"]
    );
}

#[test]
fn markdown_links_with_titles_or_angle_brackets_are_resolved() {
    let f = Fixture::new();
    f.write(
        "A.md",
        "[titled](B.md \"A title\")\n\n[angle](<My Page.md>)\n",
    );
    f.write("B.md", "");
    f.write("My Page.md", "");
    let response = query(&f.request(&["A.md"], 1, 0)).unwrap();
    assert_eq!(paths(&response), ["A.md", "B.md", "My Page.md"]);
    let texts: Vec<_> = response.links_by_source[&locator("A.md")]
        .iter()
        .map(|link| link.link_original_text.as_str())
        .collect();
    // The destination without its title or angle brackets, as a Markdown
    // renderer reports it.
    assert_eq!(texts, ["B.md", "My Page.md"]);
}

#[test]
fn excalidraw_keeps_physical_path_and_reports_detected_format() {
    let f = Fixture::new();
    f.write("A.md", "![[Drawing.excalidraw]]");
    f.write(
        "Drawing.excalidraw.md",
        "---\nexcalidraw-plugin: parsed\n---\n[[B]]",
    );
    f.write("B.md", "");
    let response = query(&f.request(&["A.md"], 2, 0)).unwrap();
    assert_eq!(paths(&response), ["A.md", "B.md", "Drawing.excalidraw.md"]);
    assert_eq!(
        node(&response, "Drawing.excalidraw.md").file.format,
        "excalidraw"
    );
    assert_eq!(
        response.links_by_source[&locator("Drawing.excalidraw.md")][0].link_source_page_path,
        locator("Drawing.excalidraw.md")
    );
}

#[test]
fn frontmatter_parsing_requires_both_leading_delimiter_and_requested_substring() {
    let f = Fixture::new();
    f.write("A.md", "tracked: true\n---\n");
    f.write("B.md", "---\nother: [ malformed\n---\ntracked: true");
    f.write("C.md", "---\ntracked: true\nother: value\n---\n");
    let mut request = f.request(&[""], 0, 0);
    request.query.metrics = true;
    request.index.frontmatter = vec![field("tracked")];
    let response = query(&request).unwrap();
    assert_eq!(response.metrics.as_ref().unwrap().yaml_parses, 1);
    assert!(response.diagnostics.is_empty());
    assert_eq!(node(&response, "C.md").file.metadata["tracked"], true);
    assert!(node(&response, "A.md").file.metadata.is_empty());
    f.write("B.md", "---\ntracked: [ malformed\n---\n");
    let response = query(&request).unwrap();
    assert!(response.complete);
    assert_eq!(response.diagnostics.len(), 1);
    assert_eq!(response.diagnostics[0].code, "malformedFrontmatter");
    request.index.frontmatter.clear();
    let response = query(&request).unwrap();
    assert_eq!(response.metrics.as_ref().unwrap().yaml_parses, 0);
    assert!(response.diagnostics.is_empty());
}

#[test]
fn missing_frontmatter_delimiter_is_diagnosed_only_for_requested_substrings() {
    let f = Fixture::new();
    f.write("A.md", "---\nother: [broken");
    let mut request = f.request(&["A.md"], 0, 0);
    request.index.frontmatter = vec![field("tracked")];
    assert!(query(&request).unwrap().diagnostics.is_empty());
    f.write("A.md", "---\ntracked: true");
    assert_eq!(
        query(&request).unwrap().diagnostics[0].code,
        "malformedFrontmatter"
    );
}

#[test]
fn field_selection_changes_rescan_metadata_without_reparsing_unchanged_links() {
    let f = Fixture::new();
    f.write("A.md", "---\none: 1\ntwo: 2\n---\n[[B]]");
    f.write("B.md", "");
    let mut request = f.request(&["A.md"], 1, 0);
    request.query.metrics = true;
    request.index.frontmatter = vec![field("one")];
    assert_eq!(
        query(&request)
            .unwrap()
            .metrics
            .as_ref()
            .unwrap()
            .link_parses,
        2
    );
    let warm = query(&request).unwrap();
    assert_eq!(warm.metrics.as_ref().unwrap().files_read, 0);
    assert_eq!(warm.metrics.as_ref().unwrap().yaml_parses, 0);
    request.index.frontmatter = vec![field("two")];
    let changed = query(&request).unwrap();
    assert_eq!(changed.metrics.as_ref().unwrap().link_parses, 0);
    assert_eq!(changed.metrics.as_ref().unwrap().files_read, 2);
    assert_eq!(node(&changed, "A.md").file.metadata.len(), 1);
    assert_eq!(node(&changed, "A.md").file.metadata["two"], 2);
}

#[test]
fn cache_rebuild_and_no_cache_match_incremental_results_after_edits_additions_and_deletions() {
    let f = Fixture::new();
    f.write("A.md", "[[Idea]]");
    f.write("nested/Idea.md", "");
    let mut request = f.request(&["A.md"], 2, 1);
    request.query.metrics = true;
    query(&request).unwrap();
    f.write("Idea.md", "[[A]]");
    f.write("Incoming.md", "[[A]]");
    let incremental = query(&request).unwrap();
    assert_eq!(incremental.metrics.as_ref().unwrap().files_read, 2);
    request.index.rebuild = true;
    let rebuilt = query(&request).unwrap();
    assert_eq!(paths(&incremental), paths(&rebuilt));
    assert_eq!(
        serde_json::to_value(&incremental.links_by_source).unwrap(),
        serde_json::to_value(&rebuilt.links_by_source).unwrap()
    );
    fs::remove_file(f.root().join("Idea.md")).unwrap();
    request.index.rebuild = false;
    let removed = query(&request).unwrap();
    assert_eq!(removed.metrics.as_ref().unwrap().files_read, 0);
    request.index.no_cache = true;
    request.index.cache_directory = Some(f.temp.path().join("unused"));
    assert_eq!(paths(&removed), paths(&query(&request).unwrap()));
    assert!(!f.temp.path().join("unused").exists());
}

#[test]
fn strict_index_failure_preserves_cache_and_best_effort_is_explicitly_incomplete() {
    let f = Fixture::new();
    f.write("A.md", "");
    let mut request = f.request(&["A.md"], 0, 0);
    query(&request).unwrap();
    let cache = fs::read_dir(f.temp.path().join("cache"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "json"))
        .unwrap();
    let before = fs::read(&cache).unwrap();
    f.write("Broken.md", [0xff, 0xfe]);
    assert!(query(&request).is_err());
    assert_eq!(before, fs::read(&cache).unwrap());
    request.index.best_effort = true;
    let partial = query(&request).unwrap();
    assert!(!partial.complete);
    assert_eq!(paths(&partial), ["A.md"]);
    assert_eq!(partial.diagnostics[0].path, locator("Broken.md"));
    assert_eq!(before, fs::read(&cache).unwrap());
}

#[cfg(unix)]
#[test]
fn symlinks_are_skipped_by_default_and_opt_in_stays_inside_root_deduplicates_and_detects_cycles() {
    use std::os::unix::fs::symlink;
    let f = Fixture::new();
    f.write("A.md", "[[alias]] [[escape]]");
    f.write("inside/real.md", "");
    fs::write(f.temp.path().join("outside.md"), "[[A]]").unwrap();
    symlink("inside/real.md", f.root().join("alias.md")).unwrap();
    symlink("inside/real.md", f.root().join("alias2.md")).unwrap();
    symlink(f.temp.path().join("outside.md"), f.root().join("escape.md")).unwrap();
    symlink("escape.md", f.root().join("chain.md")).unwrap();
    symlink("..", f.root().join("inside/loop")).unwrap();
    let mut request = f.request(&["A.md"], 1, 0);
    let skipped = query(&request).unwrap();
    assert_eq!(paths(&skipped), ["A.md"]);
    assert_eq!(
        skipped
            .diagnostics
            .iter()
            .filter(|d| d.code == "symlinkSkipped")
            .count(),
        5
    );
    request.index.symlinks = Symlinks::FollowInternal;
    let followed = query(&request).unwrap();
    assert_eq!(paths(&followed), ["A.md", "inside/real.md"]);
    assert!(followed.complete);
    assert_eq!(
        followed
            .diagnostics
            .iter()
            .filter(|d| d.code == "symlinkOutsideRoot")
            .count(),
        2
    );
    assert!(followed
        .diagnostics
        .iter()
        .any(|d| d.code == "symlinkCycle"));
    request.query.rules.push(Rule {
        path: locator("inside"),
        subtree: true,
        exclude: true,
        ..Default::default()
    });
    assert_eq!(paths(&query(&request).unwrap()), ["A.md"]);
}

#[test]
fn metrics_are_opt_in_without_changing_query_results() {
    let f = Fixture::new();
    f.write("A.md", "[[B]]");
    f.write("B.md", "");
    let mut request = f.request(&["A.md"], 1, 0);
    let graph = Graph::open(&request.sources, &request.index).unwrap();
    let normal = graph.query(&request.query).unwrap();
    assert!(normal.metrics.is_none());
    let normal_json = serde_json::to_value(&normal).unwrap();
    assert!(normal_json.get("metrics").is_none());

    request.query.metrics = true;
    let measured = graph.query(&request.query).unwrap();
    let metrics = measured.metrics.as_ref().unwrap();
    assert_eq!(metrics.indexed_files, 2);
    assert_eq!(metrics.files_read, 2);
    assert!(metrics.phases_ms.contains_key("query"));
    let mut measured_json = serde_json::to_value(&measured).unwrap();
    measured_json.as_object_mut().unwrap().remove("metrics");
    assert_eq!(measured_json, normal_json);

    request.query.metrics = false;
    assert_eq!(
        serde_json::to_value(graph.query(&request.query).unwrap()).unwrap(),
        normal_json
    );
}

#[test]
fn cli_metrics_are_opt_in_for_direct_and_json_requests() {
    let f = Fixture::new();
    f.write("A.md", "[[B]]");
    f.write("B.md", "");
    let mut request = f.request(&["A.md"], 1, 0);
    request.index.no_cache = true;
    let request_file = f.temp.path().join("request.json");
    fs::write(&request_file, serde_json::to_vec(&request).unwrap()).unwrap();
    let normal = serde_json::to_value(query(&request).unwrap()).unwrap();
    for json_request in [false, true] {
        for metrics in [false, true] {
            let mut command = Command::new(env!("CARGO_BIN_EXE_linkrange"));
            command.arg("query");
            if json_request {
                command.arg("--request").arg(&request_file);
            } else {
                command
                    .arg("--source")
                    .arg(format!("source={}", f.root().display()));
                command.args(["--start", "source://source/A.md", "--no-cache"]);
            }
            if metrics {
                command.arg("--metrics");
            }
            let output = command.output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let mut response: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(response.get("metrics").is_some(), metrics);
            if metrics {
                assert_eq!(response["metrics"]["indexedFiles"], 2);
                assert!(response["metrics"]["phasesMs"]["query"].is_number());
                response.as_object_mut().unwrap().remove("metrics");
            }
            assert_eq!(response, normal);
        }
    }

    // A JSON query can request metrics without the CLI flag.
    request.query.metrics = true;
    fs::write(&request_file, serde_json::to_vec(&request).unwrap()).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_linkrange"))
        .args(["query", "--request"])
        .arg(&request_file)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let response: Response = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(response.metrics.unwrap().indexed_files, 2);
}

#[test]
fn cli_exercises_public_request_and_emits_json_and_structured_errors() {
    let f = Fixture::new();
    f.write("A.md", "[[B]]");
    f.write("B.md", "");
    let path = f.temp.path().join("request.json");
    fs::write(
        &path,
        serde_json::to_vec(&f.request(&["A.md"], 1, 0)).unwrap(),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_linkrange"))
        .arg("query")
        .arg("--request")
        .arg(&path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let response: Response = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(paths(&response), ["A.md", "B.md"]);
    let output = Command::new(env!("CARGO_BIN_EXE_linkrange"))
        .args(["query", "--source"])
        .arg(format!("source={}", f.root().display()))
        .args(["--start", "source://source/Missing.md"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&output.stderr).unwrap()["code"],
        "queryFailed"
    );
}

#[test]
fn relative_links_cannot_escape_root_and_accidentally_resolve_to_a_root_file() {
    let f = Fixture::new();
    f.write("A.md", "[escaped](../B.md)");
    f.write("B.md", "");
    let response = query(&f.request(&["A.md"], 1, 0)).unwrap();
    assert_eq!(paths(&response), ["A.md"]);
    assert!(response.links_by_source[&locator("A.md")][0]
        .target
        .is_none());
}

#[test]
fn equally_short_routes_preserve_discovery_order_for_stable_breadcrumbs() {
    // Given two equal routes where the authored first branch sorts last.
    let fixture = Fixture::new();
    fixture.write("A.md", "[[Z]] [[B]]");
    fixture.write("Z.md", "[[Target]]");
    fixture.write("B.md", "[[Target]]");
    fixture.write("Target.md", "");
    // When the bounded graph is built, then the first discovered route wins.
    let response = query(&fixture.request(&["A.md"], 2, 0)).unwrap();
    assert_eq!(
        node(&response, "Target.md").route,
        ["A.md", "Z.md", "Target.md"].map(locator)
    );
}

#[test]
fn explicit_physical_excalidraw_filenames_resolve_in_wikilinks_and_markdown() {
    let fixture = Fixture::new();
    fixture.write(
        "A.md",
        "[[nested/drawing.excalidraw.md|drawing]] [drawing](nested/drawing.excalidraw.md)",
    );
    fixture.write(
        "nested/drawing.excalidraw.md",
        "---\nexcalidraw-plugin: parsed\n---\n",
    );
    let mut request = fixture.request(&["A.md"], 1, 0);
    request.query.explain_resolution = true;
    let response = query(&request).unwrap();
    assert_eq!(
        paths(&response),
        vec!["A.md", "nested/drawing.excalidraw.md"]
    );
    assert_eq!(
        node(&response, "nested/drawing.excalidraw.md").file.format,
        "excalidraw"
    );
    for link in &response.links_by_source[&locator("A.md")] {
        assert_eq!(
            link.target.as_deref(),
            Some(locator("nested/drawing.excalidraw.md").as_str())
        );
        assert_eq!(
            link.resolution.as_ref().unwrap().candidates,
            vec![locator("nested/drawing.excalidraw.md")]
        );
    }
}

#[test]
fn route_steps_preserve_the_arrival_that_enabled_each_hop_despite_a_shorter_display_route() {
    // Given Hub has a short arrival with no incoming budget, and a longer one
    // through an override that permits Incoming -> Hub to be followed backwards.
    let f = Fixture::new();
    f.write("Start.md", "[[Taxonomy]] [[Hub]]");
    f.write("Taxonomy.md", "[[Hub]]");
    f.write("Hub.md", "");
    f.write("Incoming.md", "[[Hub]] [[Target]]");
    f.write("Target.md", "");
    let mut request = f.request(&["Start.md"], 3, 1);
    request.query.rules.push(Rule {
        path: locator("Taxonomy.md"),
        outlinks: Some(3),
        inlinks: Some(2),
        ..Default::default()
    });
    // When queried cold, warm, and through the CLI, the same route evidence survives.
    let mut responses = vec![query(&request).unwrap(), query(&request).unwrap()];
    let request_file = f.temp.path().join("request.json");
    fs::write(&request_file, serde_json::to_vec(&request).unwrap()).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_linkrange"))
        .args(["query", "--request"])
        .arg(&request_file)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    responses.push(serde_json::from_slice(&output.stdout).unwrap());
    for response in responses {
        // Then Hub's own shortest explanation remains direct, with no incoming budget.
        let hub = node(&response, "Hub.md");
        assert_eq!(hub.route, ["Start.md", "Hub.md"].map(locator));
        assert_eq!((hub.depth, hub.remaining_inlinks), (1, 0));
        assert!(!hub.route_steps.last().unwrap().retained_for_traversal);
        assert_eq!(hub.alternative_routes.len(), 1);
        assert!(
            hub.alternative_routes[0]
                .last()
                .unwrap()
                .retained_for_traversal
        );
        assert_eq!(
            hub.alternative_routes[0]
                .iter()
                .map(|step| step.path.as_str())
                .collect::<Vec<_>>(),
            ["Start.md", "Taxonomy.md", "Hub.md"].map(locator)
        );
        assert_eq!(
            hub.alternative_routes[0].last().unwrap().remaining_inlinks,
            1
        );
        let target = node(&response, "Target.md");
        assert_eq!(
            target.route,
            [
                "Start.md",
                "Taxonomy.md",
                "Hub.md",
                "Incoming.md",
                "Target.md"
            ]
            .map(locator)
        );
        let steps = &target.route_steps;
        assert_eq!(
            steps
                .iter()
                .map(|step| (
                    step.depth,
                    step.remaining_outlinks,
                    step.remaining_inlinks,
                    step.via.as_str()
                ))
                .collect::<Vec<_>>(),
            [
                (0, 3, 1, "start"),
                (1, 3, 2, "outlink"),
                (2, 2, 1, "outlink"),
                (3, 1, 0, "inlink"),
                (4, 0, 0, "outlink")
            ]
        );
        assert_eq!(
            steps[1].inherited,
            Some(TraversalState {
                remaining_outlinks: 2,
                remaining_inlinks: 0
            })
        );
        assert_eq!(
            (steps[1].overridden_outlinks, steps[1].overridden_inlinks),
            (Some(3), Some(2))
        );
        for n in &response.nodes {
            assert_eq!(
                n.route_steps
                    .iter()
                    .map(|step| step.path.clone())
                    .collect::<Vec<_>>(),
                n.route
            );
            let last = n.route_steps.last().unwrap();
            assert_eq!(
                (
                    last.depth,
                    last.remaining_outlinks,
                    last.remaining_inlinks,
                    last.inclusion
                ),
                (
                    n.depth,
                    n.remaining_outlinks,
                    n.remaining_inlinks,
                    n.inclusion
                )
            );
        }
    }
}

#[test]
fn a_zero_override_preserves_the_stronger_arrival_for_explanation_without_traversing_it() {
    // Given a direct 2/0 arrival and a longer 2/1 arrival, both reset to 2/0 at Hub.
    let f = Fixture::new();
    f.write("Taxonomy.md", "[[Hub]]");
    f.write("Hub.md", "[[Tail]]");
    f.write("Tail.md", "");
    f.write("Incoming.md", "[[Hub]] [[Target]]");
    f.write("Target.md", "");
    let mut request = f.request(&["Start.md"], 3, 1);
    request.query.rules = vec![
        Rule {
            path: locator("Taxonomy.md"),
            outlinks: Some(3),
            inlinks: Some(2),
            ..Default::default()
        },
        Rule {
            path: locator("Hub.md"),
            inlinks: Some(0),
            ..Default::default()
        },
    ];
    for links in ["[[Taxonomy]] [[Hub]]", "[[Hub]] [[Taxonomy]]"] {
        f.write("Start.md", links);
        // When the override collapses the arrivals to one useful traversal state.
        let response = query(&request).unwrap();
        let hub = node(&response, "Hub.md");
        assert_eq!(hub.route, ["Start.md", "Hub.md"].map(locator));
        assert_eq!(
            hub.states,
            [TraversalState {
                remaining_outlinks: 2,
                remaining_inlinks: 0
            }]
        );
        // Then the longer route still explains the actual 1 -> 0 override.
        assert_eq!(hub.alternative_routes.len(), 1);
        let steps = &hub.alternative_routes[0];
        assert_eq!(
            steps.iter().map(|s| s.path.as_str()).collect::<Vec<_>>(),
            ["Start.md", "Taxonomy.md", "Hub.md"].map(locator)
        );
        let arrival = steps.last().unwrap();
        assert!(hub.route_steps.last().unwrap().retained_for_traversal);
        assert!(!arrival.retained_for_traversal);
        assert_eq!(arrival.inherited.as_ref().unwrap().remaining_inlinks, 1);
        assert_eq!(arrival.overridden_inlinks, Some(0));
        assert_eq!(arrival.remaining_inlinks, 0);
        // Explanation-only arrivals never revive incoming traversal or propagate duplicate routes.
        assert!(!paths(&response).contains(&"Incoming.md".to_string()));
        assert!(!paths(&response).contains(&"Target.md".to_string()));
        assert!(node(&response, "Tail.md").alternative_routes.is_empty());
    }
}

#[test]
fn overrides_preserve_separate_pre_override_maxima_without_retaining_every_redundant_arrival() {
    // Given three different inherited budget pairs that two overrides collapse to 2/0.
    let f = Fixture::new();
    for start in ["Out", "Balanced", "In"] {
        f.write(&format!("{start}.md"), "[[Hub]]");
    }
    f.write("Hub.md", "[[Out]]");
    let mut request = f.request(&["Out.md", "Balanced.md", "In.md"], 0, 0);
    for (start, (outlinks, inlinks)) in
        request
            .query
            .starts
            .iter_mut()
            .zip([(6, 1), (4, 3), (2, 5)])
    {
        start.depths = Some(Depths { outlinks, inlinks });
    }
    request.query.rules.push(Rule {
        path: locator("Hub.md"),
        outlinks: Some(2),
        inlinks: Some(0),
        ..Default::default()
    });
    // When querying a graph that also contains a cycle.
    let response = query(&request).unwrap();
    let hub = node(&response, "Hub.md");
    let routes: Vec<_> = std::iter::once(&hub.route_steps)
        .chain(&hub.alternative_routes)
        .collect();
    // Then each maximum has its real route, never a fabricated 5/4 inherited pair.
    assert_eq!(
        routes
            .iter()
            .map(|r| r.last().unwrap().inherited.clone().unwrap())
            .collect::<Vec<_>>(),
        [
            TraversalState {
                remaining_outlinks: 5,
                remaining_inlinks: 0
            },
            TraversalState {
                remaining_outlinks: 1,
                remaining_inlinks: 4
            },
        ]
    );
    assert_eq!(
        hub.states,
        [TraversalState {
            remaining_outlinks: 2,
            remaining_inlinks: 0
        }]
    );
}

#[test]
fn alternative_routes_preserve_every_useful_budget_pair_without_synthesizing_the_maxima() {
    // Given three starts supply Hub with 5/0, 3/2, and 1/4 remaining budgets.
    let f = Fixture::new();
    for start in ["Out", "Balanced", "In"] {
        f.write(&format!("{start}.md"), "[[Hub]]");
    }
    f.write("Hub.md", "");
    f.write("Incoming1.md", "[[Hub]]");
    f.write("Incoming2.md", "[[Incoming1]]");
    f.write("Incoming3.md", "[[Incoming2]]");
    let mut request = f.request(&["Out.md", "Balanced.md", "In.md"], 0, 0);
    for (start, (outlinks, inlinks)) in
        request
            .query
            .starts
            .iter_mut()
            .zip([(6, 1), (4, 3), (2, 5)])
    {
        start.depths = Some(Depths { outlinks, inlinks });
    }
    // When the graph is queried, each useful pair retains its own complete explanation.
    let response = query(&request).unwrap();
    let hub = node(&response, "Hub.md");
    let routes: Vec<_> = std::iter::once(&hub.route_steps)
        .chain(&hub.alternative_routes)
        .collect();
    assert_eq!(
        routes
            .iter()
            .map(|route| {
                let step = route.last().unwrap();
                (step.remaining_outlinks, step.remaining_inlinks)
            })
            .collect::<Vec<_>>(),
        [(5, 0), (3, 2), (1, 4)]
    );
    assert_eq!(
        routes
            .iter()
            .map(|route| route[0].path.as_str())
            .collect::<Vec<_>>(),
        ["Out.md", "Balanced.md", "In.md"].map(locator)
    );
    // Then the intermediate tradeoff is retained, and the synthetic 5/4 arrival does not exist.
    assert!(routes
        .iter()
        .all(|route| route.last().unwrap().retained_for_traversal));
    assert!(paths(&response).contains(&"Incoming2.md".to_string()));
    assert!(!paths(&response).contains(&"Incoming3.md".to_string()));
    assert!(!hub
        .states
        .iter()
        .any(|state| state.remaining_outlinks == 5 && state.remaining_inlinks == 4));
}
