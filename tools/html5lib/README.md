# html5lib tree-construction conformance

rENDER's HTML parser measured against the reference tree-construction suite.

**The measurement is the deliverable.** The runner is only the instrument, and it
reports four separate outcomes rather than one percentage, because a bare
`pass / total` counts a test it could not even attempt the same as a test whose
tree is wrong, and those are not the same claim about the engine.

| outcome | meaning |
| --- | --- |
| **pass** | the parsed tree equals the suite's expected tree |
| **engine defect** | the trees differ in a way that matters |
| **acceptable difference** | they differ and it does not matter; every such rule prints its reason |
| **unimplemented feature** | the test exercises something this engine does not do, and the test says so |
| **harness limitation** | the runner could not evaluate it |

The classification is a rule table, not a heuristic, and its fall-through is
**engine defect**. A runner that invents excuses for what it does not understand
is how a project ends up reporting a number it cannot defend.

## Fetching the suite (pinned, never committed)

```powershell
powershell -File tools/html5lib/fetch-html5lib.ps1
```

The cache lands in `tools/html5lib/.cache/`, which is gitignored: the suite is
third-party test data at a fixed revision, and a committed copy would rot out of
sync with the pin.

Two revisions are fetched, because the corpus has two homes:

| source | revision | files | what it is |
| --- | --- | --- | --- |
| `html5lib/html5lib-tests` | `9329e64694e7835d0dcff9811e22856ef6ad16f9` | 57 `tree-construction/*.dat` | the suite everyone means by "html5lib tests" |
| `web-platform-tests/wpt` | `c7fdee80f3f17b4e9813964916afdfd57ace863f` | 61 `html/syntax/parsing/resources/*.dat` | where those files live now |

**Pin `9329e64`, not `HEAD`.** html5lib-tests' HEAD commit
(`224991ec10db04f056a89eed8b0bd8695fd2950e`, 2026-06-26) is titled *"Tree
construction tests have moved to WPT"* and **deletes** `tree-construction/`,
`tokenizer/`, `serializer/` and `encoding/`. Pinning HEAD would fetch an empty
corpus and report a vacuous 100%. `9329e64` is the parent: the last revision that
still contains the tree-construction tests.

The WPT revision is the same one `tools/fetch-wpt.ps1` pins, and its copy is a
strict superset: four files the html5lib copy no longer carries
(`processing-instructions.dat`, `scripted_adoption01.dat`, `scripted_ark.dat`,
`scripted_webkit01.dat`) plus any edits to the shared ones.

The fetch is a `codeload.github.com` tarball per source, extracted by path prefix.
It needs no credentials. The WPT tarball is about 100 MB and takes minutes; the
corpus out of it is 61 small files. The script refuses to leave a partial suite
behind rather than reporting a number from half a corpus.

## Running it

```sh
cargo run -p render-html --example html5lib                    # the report
cargo run -p render-html --example html5lib -- --suite html5lib   # one source only
cargo run -p render-html --example html5lib -- --explain        # both trees per failure
cargo run -p render-html --example html5lib -- --explain-all    # ... and the passing ones too
cargo run -p render-html --example html5lib -- --filter "adoption01.dat#5"
cargo run -p render-html --example html5lib -- --error-gaps     # parse-error deltas, every case
cargo run -p render-html --example html5lib -- --negative-control
```

`RENDER_HTML5LIB_CACHE` overrides the cache directory.

`tools/html5lib/triage.py` groups the runner's compact failure list by mechanism
and prints the distinct inputs for each, which is how the ranked mechanism table
in the report was read off.

## The `#document-fragment` cases

A test with a `#document-fragment` section is run through the HTML fragment
parsing algorithm (13.4) with the context element the test names, and its
expected tree is that fragment's children rather than a whole document's. It is
the same dump and the same diff as a document case, so the negative control's
four mutations cover it without being extended.

The report ends with a table of those cases **by context element**, because a
context element names the part of 13.4 it exercises — a `table` context is the
insertion-mode reset, an `svg` one is the foreign-content dispatcher, a
`textarea` one is the tokenizer's starting state — and because these cases were
once a tenth of the suite in a single unexamined bucket. The table also prints
the four buckets a case the engine cannot pass can be in, **including the empty
ones**, so that a bucket nobody can see is a bucket nobody counts:

| group | meaning |
| --- | --- |
| `spec-algorithm` | a specification-defined algorithm, named |
| `other-crate` | a capability in another crate |
| `ruled-out` | a browser behaviour this project has ruled out |
| `harness` | a data shape or comparison convention |

The last three are empty for this corpus **by construction**: a `.dat` file is a
string and a tree, so it cannot express a second document, a script that runs, a
fetch, a media element or a worker, and `#document-fragment` names only a
namespace and a local name.

## The negative control

```sh
cargo run -p render-html --example html5lib -- --negative-control
```

A runner that reports "0 failures" because it silently matched nothing is the
failure mode this guards against, and a pass count cannot detect it: "0 failures"
and "0 comparisons" print the same. So the suite's own expectations are mutated
four ways — the `body` element renamed, the last tree line dropped, the root's
children swapped, and every text node and attribute value perturbed — and the
runner is re-run over exactly the cases each mutation changed.

What is counted is **cases that were passing and stop passing**. A mutation that
merely re-reports cases which were already failing has proved nothing however
many there are, so those are not counted, and the report says both numbers. The
control exits non-zero if any mutation is undetected *or* vacuous.

## What is and is not compared

**Compared:** the whole tree — node kinds, element local names, namespaces,
attribute names and values, children in order, template contents, and doctypes.

**Not compared:** the `#errors` sections. The suite says only how *many* parse
errors a conformant implementation reports, and different implementations have
different vocabularies for them. That is a separate conformance requirement
(13.2.2) and it is reported as a separate line, labelled as not part of the tree
figure, because a parser can build the right tree and still report the wrong
number of errors. The report prints it under **both** readings of
`#new-errors`, because the corpus's own `tree-construction/README.md` says that
section *adds* to the count while the corpus's data says most of it renames, and
the gap between the two lines is the choice of reading rather than anything
about the parser. 13.2.2 requires a checker to report *at least one* error when
there is one and *none* when there is none, and that is the whole of the
requirement; the count beyond it measures agreement with html5lib's vocabulary,
not conformance.

**Not compared:** the `#document-fragment` serialisation, which two fragment
cases carry. It would be a third comparison with nothing in the negative control
covering it, and a `.dat` file states a serialisation as one opaque line, so a
difference in it would name no mechanism.

## The `.dat` format

Hand-written reader, `std` only, no dependency. Two things in it are not obvious
and both were bugs before they were features:

- **Newlines are not escaped.** A text node holding a newline is written as an
  opening quote, the value with its newline in it, and a closing quote, so a node
  can span several physical lines. Reading the tree one line at a time truncates
  the value and reports a "missing node" that is not missing.
- **A node's terminator is its closing sequence followed by the end of a line**,
  and the opening delimiter is consumed first. Without that, the empty value
  `""` reads as an unterminated node and a value containing its own closing
  character ends early.

### Named character references

The standalone data check covers the same 2,231 keys as WPT's
`html/syntax/parsing/named-character-references.html` using the HTML fragment
parser directly. It checks the locked `entities = 1.0.2-rc.1` table in both
directions and actual fragment text content, including 106 legacy names without
a semicolon and 93 multi-codepoint names. It does not exercise the JS harness
itself. Use the repository's existing pinned WPT revision
`c7fdee80f3f17b4e9813964916afdfd57ace863f`:

```sh
rev=c7fdee80f3f17b4e9813964916afdfd57ace863f
curl -fL "https://raw.githubusercontent.com/web-platform-tests/wpt/$rev/html/syntax/parsing/named-character-references-data.js" -o named-character-references-data.js
# Expected SHA-256:
# a7321490fad2b7b8001e2285ed1006b7d2284db63272789f6f88505206ff843f
cargo run --locked -p render-html --example named_references_wpt -- named-character-references-data.js
```

The official `resources/entities01.dat` and `entities02.dat` in the existing
tree-construction runner cover actual DOM trees and parse-error counts.
At the above revision they contributed 202 (test, scripting-mode) pairs.
The tokenizer's regression tests additionally cover valid raw query separators,
unknown semicolon-terminated references, longest match, legacy attribute
ambiguity, multi-codepoint entities, numeric overflow/surrogates/noncharacters,
and Windows-1252 control references. As specified by the WHATWG
[ambiguous ampersand state](https://html.spec.whatwg.org/multipage/parsing.html#ambiguous-ampersand-state),
an unmatched alphanumeric sequence produces an unknown-reference error only if
it terminates with a semicolon; ordinary unencoded query separators do not.
