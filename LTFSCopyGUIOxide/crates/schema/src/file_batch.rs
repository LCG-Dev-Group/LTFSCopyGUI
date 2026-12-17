//! Batch plain sibling records already in the input buffer. Any other XML stays
//! with quick-xml, including records crossing the end of the buffer.

use super::{DirectoryState, SchemaParser, is_file_record_formatting_element, is_xml_whitespace};
use quick_xml::{Reader, events::Event};
use std::io::{BufRead, Write};
use std::ops::Range;

impl<R: BufRead> SchemaParser<R> {
    pub(super) fn append_buffered_files(
        &mut self,
        state: &mut DirectoryState,
    ) -> Result<(), String> {
        // Merge imports must inject the barcode into each record.
        if self.barcode.is_some() {
            return Ok(());
        }

        // Only enter between elements, with no pending XML event.
        let mut stream = self.reader.stream();
        let buffer = stream.fill_buf().map_err(|error| error.to_string())?;
        let mut rest = buffer;
        let mut record = Vec::new();

        // Reuse the last validated layout across directories and input buffers.
        loop {
            let input = rest.trim_ascii_start();
            if !input.starts_with(b"<file>") {
                break;
            }

            let matched = self.file_pattern.compact(input, &mut record).or_else(|| {
                self.file_pattern = Pattern::read(input)?;
                self.file_pattern.compact(input, &mut record)
            });
            let Some((tail, size)) = matched else { break };

            // Commit a complete record and its index entry together.
            let offset = self.store.file_records_position;
            let length = record.len() as i64;
            self.store
                .file_records
                .write_all(&record)
                .map_err(|error| error.to_string())?;
            self.store.file_records_position += length;
            self.store
                .index_child_file(state, offset, length, Some(size))?;
            rest = tail;
        }

        // A partial match never advances the input or writes a partial record.
        let consumed = buffer.len() - rest.len();
        stream.consume(consumed);
        Ok(())
    }
}

// Each literal covers all markup and indentation between two scalar values.
struct Literal {
    source: Range<usize>,
    compact: Range<usize>,
    before_length: bool,
}

#[derive(Default)]
pub(super) struct Pattern {
    source: Vec<u8>,
    literals: Vec<Literal>,
    markup: Vec<u8>,
}

impl Pattern {
    fn read(input: &[u8]) -> Option<Self> {
        // Let quick-xml validate the first complete file in the current buffer.
        let mut reader = Reader::from_reader(input);
        let mut result = Self::default();
        let (mut start, mut compact_start) = (0, 0);
        let mut depth = 0;
        let mut scalar = false;
        let mut length = false;
        let mut seen_length = false;

        // Record one literal per scalar and one final closing literal.
        loop {
            let pos = reader.buffer_position() as usize;
            let event = reader.read_event().ok()?;
            let end = reader.buffer_position() as usize;
            match event {
                // Restrict the pattern to plain tags and scalar leaf elements.
                Event::Start(tag) if !scalar && end - pos == tag.name().as_ref().len() + 2 => {
                    depth += 1;
                    let name = tag.local_name();
                    scalar = !is_file_record_formatting_element(name.as_ref());
                    length = depth == 2 && name.as_ref() == "length";
                    if length && seen_length {
                        return None;
                    }
                    seen_length |= length;
                }

                // Closing tags must have the same spelling that Writer would emit.
                Event::End(tag) if end - pos == tag.name().as_ref().len() + 3 => {
                    depth -= 1;
                    scalar = false;
                }

                // Keep indentation in the match but omit it from the compact output.
                Event::Text(_) if scalar => {
                    result.literals.push(Literal {
                        source: start..pos,
                        compact: compact_start..result.markup.len(),
                        before_length: length,
                    });
                    start = end;
                    compact_start = result.markup.len();
                    continue;
                }
                Event::Text(text) if is_xml_whitespace(text.as_ref()) => continue,
                _ => return None,
            }

            // The final literal ends at the original closing file tag.
            result.markup.extend_from_slice(&input[pos..end]);
            if depth == 0 {
                result.literals.push(Literal {
                    source: start..end,
                    compact: compact_start..result.markup.len(),
                    before_length: false,
                });
                result.source.extend_from_slice(&input[..end]);
                return Some(result);
            }
        }
    }

    fn compact<'a>(&self, mut input: &'a [u8], output: &mut Vec<u8>) -> Option<(&'a [u8], i64)> {
        // A matching record can only differ inside the validated text spans.
        output.clear();
        let mut size = 0;
        let (last, fields) = self.literals.split_last()?;
        for field in fields {
            input = input.strip_prefix(&self.source[field.source.clone()])?;
            let end = input.iter().position(|&b| b == b'<')?;
            let text = &input[..end];
            // General references require the regular reader's whitelist validation.
            if text.contains(&b'&') {
                return None;
            }

            // The layout identifies the direct length even when other fields vary.
            if field.before_length {
                size = std::str::from_utf8(text).ok()?.trim().parse().unwrap_or(0);
            }
            output.extend_from_slice(&self.markup[field.compact.clone()]);
            output.extend_from_slice(text);
            input = &input[end..];
        }

        // Verify the final closing tags and the UTF-8 of all substituted text.
        input = input.strip_prefix(&self.source[last.source.clone()])?;
        output.extend_from_slice(&self.markup[last.compact.clone()]);
        std::str::from_utf8(output).ok()?;
        Some((input, size))
    }
}
