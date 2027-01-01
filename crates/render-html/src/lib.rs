//! WHATWG-oriented HTML tokenization and tree construction.

mod encoding;
mod serialization;
mod tokenizer;
mod tree_builder;

pub use encoding::{
    DecodedHtml, EncodingDeclarationSource, HtmlDecodeDiagnostic, HtmlDecodeDiagnosticCode,
    HtmlDecodeError, HtmlDecodeLimits, HtmlDecodeOptions, HtmlEncodingSource, decode_html_bytes,
    decode_html_document_bytes,
};
pub use serialization::{
    serialize_html_fragment, serialize_html_fragment_with_scripting, serialize_html_node,
    serialize_html_node_with_scripting,
};
pub use tokenizer::{
    AttributeToken, ContentModel, DoctypeToken, HtmlParseError, HtmlParseErrorCode, TagToken,
    Token, Tokenizer,
};
pub use tree_builder::{
    DocumentParser, FragmentContext, FragmentParseOutput, ParseOutput, QuirksMode, parse_document,
    parse_document_with_scripting, parse_html_fragment_with_scripting, parse_inert_html_document,
};

#[cfg(test)]
mod stream_tests {
    use super::*;

    #[test]
    fn every_character_boundary_preserves_the_document_and_errors() {
        for html in [
            "<!doctype html>\r\n<head><script><!--<script>inner</script>--></script><style>x>y{}</style><body>a&amp;b\r\n<p id='a>b'>text",
            "<table>1>2<tr><td><b>X<i>Y</b>Z</i></table><!--a>b--><svg><![CDATA[a>b]]></svg>",
            "<title>a>b</title><textarea>&#x4f60;>\r\nz</textarea><?x y?><p>&notin; &#1; &#x3e;<foo x='>'",
            "<pre>\r\n>abc</pre><template><link href=x></template><noscript><img src=x></noscript><p>last",
        ] {
            let expected = parse_document(html);
            for (split, _) in html.char_indices() {
                let mut parser = DocumentParser::new(true);
                parser.push(&html[..split], |_, _| {});
                parser.push(&html[split..], |_, _| {});
                let result = parser.finish(|_, _| {});
                assert_eq!(
                    serialize_html_fragment(&result.dom, result.dom.document()),
                    serialize_html_fragment(&expected.dom, expected.dom.document()),
                    "split {split} in {html}"
                );
                assert_eq!(result.errors, expected.errors, "split {split} in {html}");
                assert_eq!(result.quirks_mode, expected.quirks_mode);
            }
        }
    }

    #[test]
    fn notifies_only_complete_attached_resource_elements() {
        let mut parser = DocumentParser::new(true);
        let mut urls = Vec::new();
        let mut record = |dom: &render_dom::Dom, node| {
            if let Some(url) = dom.attribute(node, "href").unwrap() {
                urls.push(url.to_owned());
            }
        };
        parser.push("<template><link href=ignored></template><script>'<link href=no>'</script><!--<link href=no>--><link href='a>", &mut record);
        parser.push("b'><link href='incomplete", &mut record);
        let _ = parser.finish(record);
        assert_eq!(urls, ["a>b"]);
    }
}
