//! Top-level Responses request body helpers.

/// Joins instruction texts with `"\n\n"`.
///
/// Returns [`None`] when the iterator is empty. When at least one text is
/// present, returns `Some` even if the joined string is empty (dialects that
/// omit empty instructions should filter after join).
#[must_use]
pub fn join_instruction_texts<'a, I>(texts: I) -> Option<String>
where
    I: IntoIterator<Item = &'a str>,
{
    let mut iter = texts.into_iter();
    let first = iter.next()?.to_owned();
    Some(iter.fold(first, |mut joined, text| {
        joined.push_str("\n\n");
        joined.push_str(text);
        joined
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn join_instructions_empty_single_and_multi() {
        assert_eq!(join_instruction_texts(std::iter::empty::<&str>()), None);
        assert_eq!(join_instruction_texts(["only"]), Some("only".to_owned()));
        assert_eq!(
            join_instruction_texts(["a", "b", "c"]),
            Some("a\n\nb\n\nc".to_owned())
        );
        // Present empty segment still yields Some (caller may filter).
        assert_eq!(join_instruction_texts([""]), Some(String::new()));
    }
}
