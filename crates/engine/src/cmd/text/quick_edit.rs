//! Rapid-writing paragraph and character editing commands: duplicate paragraph, delete paragraph,
//! open a blank paragraph above or below without splitting the current line, and transpose
//! adjacent characters.

use wordcraft_doc::{InlineObject, Paragraph, RevisionKind};

use super::{
    Block, COLUMN_BREAK, CmdError, CmdResult, OBJ, PAGE_BREAK, Path, Pos, Selection, Session, StoryRef, Value, delete_selection, sel_result,
    split_para,
};
use crate::cmd::new_revision;

/// Selected contiguous paragraph range `(story, first_path, i0, i1)` in a single container,
/// excluding a trailing paragraph touched only at offset 0.
fn selected_para_range(s: &Session, verb: &str) -> Result<(StoryRef, Path, usize, usize), CmdError> {
    let (a, b) = s.sel.ordered();
    if a.story != b.story || a.path.parent() != b.path.parent() {
        return Err(CmdError::Failed(format!("select paragraphs in one place (not across table cells) to {verb} them")));
    }
    let i0 = a.path.last();
    let mut i1 = b.path.last();
    if i1 > i0 && b.off == 0 {
        i1 -= 1;
    }
    let Some(bl) = s.doc.container(a.story, &a.path) else {
        return Err(CmdError::Failed("no paragraph at caret".into()));
    };
    if i1 >= bl.len() {
        return Err(CmdError::Failed("no paragraph at caret".into()));
    }
    for idx in i0..=i1 {
        if !matches!(bl.get(idx).map(|blk| &**blk), Some(Block::Para(_))) {
            return Err(CmdError::Failed(format!("select paragraphs without tables to {verb}")));
        }
    }
    Ok((a.story, a.path.with_last(i0), i0, i1))
}

/// Removes objects that must remain unique to one anchor/range (comments, bookmarks, permission
/// ranges, footnote/endnote references) and clears revision/section metadata on a duplicated copy.
fn sanitize_duplicate(p: &mut Paragraph, insert_rev: Option<u32>) {
    p.section = None;
    p.props.fmt_change = None;
    p.props.num_change = None;
    // Drop previously tracked deletions so the duplicate carries only live content.
    for range in p.deleted_ranges().into_iter().rev() {
        let _ = p.delete(range.start, range.end);
    }
    let unique_offsets: Vec<usize> = p
        .objects_with_offsets()
        .filter(|(_, o)| {
            matches!(
                o,
                InlineObject::CommentStart { .. }
                    | InlineObject::CommentEnd { .. }
                    | InlineObject::BookmarkStart { .. }
                    | InlineObject::BookmarkEnd { .. }
                    | InlineObject::PermStart { .. }
                    | InlineObject::PermEnd { .. }
                    | InlineObject::NoteRef { .. }
            )
        })
        .map(|(off, _)| off)
        .collect();
    for off in unique_offsets.into_iter().rev() {
        let _ = p.delete(off, off + OBJ.len_utf8());
    }
    for run in &mut p.runs {
        run.props.ins = insert_rev;
        run.props.del = None;
        run.props.fmt_change = None;
    }
    p.mark.ins = insert_rev;
    p.mark.del = None;
    p.mark.fmt_change = None;
    p.normalize();
    p.touch();
}

/// `text.duplicateParagraph`: duplicate the current paragraph (or all contiguous selected
/// paragraphs in the same container) immediately below, moving the caret or selection to the copy.
pub(super) fn duplicate_paragraph(s: &mut Session, _: &Value) -> CmdResult {
    s.goal_x = None;
    s.pending = None;
    s.pending_at = None;
    if crate::cmd::controls::refuses_paragraph(s) || crate::cmd::objects::object_selection(s).is_some() {
        return sel_result(s);
    }
    let collapsed = s.sel.is_collapsed();
    let caret_off = s.sel.focus.off;
    let (a, b) = s.sel.ordered();
    let (story, base_path, i0, i1) = selected_para_range(s, "duplicate")?;
    crate::cmd::controls::check_edit(s, &a, &b)?;

    let insert_rev = s.doc.settings.track_changes.then(|| new_revision(s, RevisionKind::Insert));
    let mut copies: Vec<Paragraph> = Vec::with_capacity(i1 - i0 + 1);
    for idx in i0..=i1 {
        let path = base_path.with_last(idx);
        let Some(frag) = s.doc.copy_block(story, &path) else {
            continue;
        };
        for block in s.doc.adopt_fragment(&frag) {
            if let Block::Para(mut p) = block {
                sanitize_duplicate(&mut p, insert_rev);
                copies.push(p);
            }
        }
    }
    let count = copies.len();
    if count == 0 {
        return sel_result(s);
    }
    for (k, para) in copies.into_iter().enumerate() {
        s.doc.insert_block(story, &base_path.with_last(i1 + 1 + k), Block::Para(para))?;
    }
    let first_new = base_path.with_last(i1 + 1);
    if collapsed {
        let pos = s.doc.clamp(&Pos { story, path: first_new, off: caret_off });
        s.sel = Selection::caret(pos);
    } else {
        let last_new = base_path.with_last(i1 + count);
        let last_len = s.doc.para(story, &last_new).map(Paragraph::len).unwrap_or(0);
        s.sel = Selection { anchor: Pos { story, path: first_new, off: 0 }, focus: Pos { story, path: last_new, off: last_len } };
    }
    sel_result(s)
}

/// Whether any content control in `story` starts inside `i0..=i1` and ends outside it (or vice versa).
fn has_straddling_control(s: &Session, story: StoryRef, parent: &[u32], i0: usize, i1: usize) -> bool {
    s.doc.control_ranges(story).into_iter().any(|r| {
        let start_in = r.start.path.parent() == parent && (i0..=i1).contains(&r.start.path.last());
        let end_in = r.end.path.parent() == parent && (i0..=i1).contains(&r.end.path.last());
        start_in != end_in
    })
}

/// `text.deleteParagraph`: delete the current paragraph (or all contiguous selected paragraphs in
/// the same container), clearing it instead when it is the sole paragraph in its container.
pub(super) fn delete_paragraph(s: &mut Session, _: &Value) -> CmdResult {
    s.goal_x = None;
    s.pending = None;
    s.pending_at = None;
    if crate::cmd::objects::object_selection(s).is_some() {
        return sel_result(s);
    }
    let (story, base_path, i0, i1) = selected_para_range(s, "delete")?;
    let start = Pos { story, path: base_path.clone(), off: 0 };
    let last_path = base_path.with_last(i1);
    let last_len = s.doc.para(story, &last_path).map(Paragraph::len).unwrap_or(0);
    let next_path = base_path.with_last(i1 + 1);
    let next_is_para = matches!(s.doc.block(story, &next_path), Some(Block::Para(_)));
    let end = if next_is_para { Pos { story, path: next_path, off: 0 } } else { Pos { story, path: last_path, off: last_len } };

    let has_other_para = s
        .doc
        .container(story, &base_path)
        .is_some_and(|bl| bl.iter().enumerate().any(|(idx, b)| !(i0..=i1).contains(&idx) && matches!(&**b, Block::Para(_))));
    let has_section = s
        .doc
        .container(story, &base_path)
        .is_some_and(|bl| (i0..=i1).any(|idx| bl.get(idx).and_then(|b| b.as_para()).is_some_and(|p| p.section.is_some())));

    if s.doc.settings.track_changes || !has_other_para || has_section || has_straddling_control(s, story, base_path.parent(), i0, i1) {
        s.sel = Selection { anchor: start, focus: end };
        delete_selection(s)?;
        crate::cmd::controls::restore_placeholder(s)?;
        return sel_result(s);
    }

    crate::cmd::controls::check_delete(s, &start, &end)?;
    for idx in (i0..=i1).rev() {
        s.doc.remove_block(story, &base_path.with_last(idx))?;
    }
    let target = if matches!(s.doc.block(story, &base_path), Some(Block::Para(_))) {
        base_path
    } else if i0 > 0 && matches!(s.doc.block(story, &base_path.with_last(i0 - 1)), Some(Block::Para(_))) {
        base_path.with_last(i0 - 1)
    } else {
        s.doc.para_paths(story).into_iter().next().unwrap_or(base_path)
    };
    s.sel = Selection::caret(Pos { story, path: target, off: 0 });
    crate::cmd::controls::restore_placeholder(s)?;
    sel_result(s)
}

/// `text.insertParagraphAbove`: insert a blank paragraph immediately above the current paragraph
/// without splitting its text, moving the caret into the new paragraph.
pub(super) fn insert_paragraph_above(s: &mut Session, _: &Value) -> CmdResult {
    s.goal_x = None;
    s.pending = None;
    s.pending_at = None;
    if crate::cmd::controls::refuses_paragraph(s) || crate::cmd::objects::object_selection(s).is_some() {
        return sel_result(s);
    }
    let start = s.sel.ordered().0;
    if s.doc.para_at(&start).is_none() {
        return sel_result(s);
    }
    let at = Pos { off: 0, ..start };
    s.sel = Selection::caret(at.clone());
    crate::cmd::controls::prepare_edit(s)?;
    let at = s.sel.focus.clone();
    let _ = s.doc.split_paragraph(&at)?;
    if s.doc.settings.track_changes {
        let rid = new_revision(s, RevisionKind::Insert);
        let p = s.doc.para_mut(at.story, &at.path)?;
        p.mark.ins = Some(rid);
        p.mark.del = None;
        p.touch();
    }
    s.sel = Selection::caret(at);
    sel_result(s)
}

/// `text.insertParagraphBelow`: insert a blank paragraph immediately below the current paragraph
/// without splitting its text, moving the caret into the new paragraph.
pub(super) fn insert_paragraph_below(s: &mut Session, _: &Value) -> CmdResult {
    s.goal_x = None;
    s.pending = None;
    s.pending_at = None;
    if crate::cmd::controls::refuses_paragraph(s) || crate::cmd::objects::object_selection(s).is_some() {
        return sel_result(s);
    }
    let end_pos = s.sel.ordered().1;
    let Some((len, is_empty)) = s.doc.para_at(&end_pos).map(|p| (p.len(), p.is_empty())) else {
        return sel_result(s);
    };
    let at = Pos { off: len, ..end_pos };
    s.sel = Selection::caret(at);
    crate::cmd::controls::prepare_edit(s)?;
    let at = s.sel.focus.clone();
    let new_pos = if is_empty {
        let next = s.doc.split_paragraph(&at)?;
        if s.doc.settings.track_changes {
            let rid = new_revision(s, RevisionKind::Insert);
            let p = s.doc.para_mut(at.story, &at.path)?;
            p.mark.ins = Some(rid);
            p.mark.del = None;
            p.touch();
        }
        next
    } else {
        split_para(s, &at)?
    };
    s.sel = Selection::caret(new_pos);
    sel_result(s)
}

/// `text.transpose`: swap the two adjacent grapheme clusters around a collapsed caret (or the last
/// two at the end of a paragraph), preserving each character's formatting and skipping objects/breaks.
pub(super) fn transpose(s: &mut Session, _: &Value) -> CmdResult {
    s.goal_x = None;
    s.pending = None;
    s.pending_at = None;
    if !s.sel.is_collapsed() || crate::cmd::objects::object_selection(s).is_some() {
        return sel_result(s);
    }
    let f = s.sel.focus.clone();
    let Some(para) = s.doc.para_at(&f) else {
        return sel_result(s);
    };
    let (a, mid, b) = if f.off > 0 && f.off < para.len() {
        (para.prev_boundary(f.off), f.off, para.next_boundary(f.off))
    } else if f.off == para.len() && f.off > 0 {
        let mid = para.prev_boundary(f.off);
        (para.prev_boundary(mid), mid, f.off)
    } else {
        return sel_result(s);
    };
    if a >= mid || mid >= b {
        return sel_result(s);
    }
    let Some(left) = para.text.get(a..mid) else { return sel_result(s) };
    let Some(right) = para.text.get(mid..b) else { return sel_result(s) };
    let forbidden = [OBJ, PAGE_BREAK, COLUMN_BREAK, '\n'];
    if left.contains(forbidden) || right.contains(forbidden) {
        return sel_result(s);
    }
    let left_str = left.to_string();
    let right_str = right.to_string();
    let mut left_props = para.props_of_char(a).clone();
    let mut right_props = para.props_of_char(mid).clone();

    let pa = Pos { off: a, ..f.clone() };
    let pb = Pos { off: b, ..f.clone() };
    crate::cmd::controls::check_delete(s, &pa, &pb)?;
    crate::cmd::controls::check_edit(s, &pa, &pb)?;

    if s.doc.settings.track_changes {
        s.sel = Selection { anchor: pa, focus: pb };
        let at = delete_selection(s)?;
        let rid = new_revision(s, RevisionKind::Insert);
        for pr in [&mut right_props, &mut left_props] {
            pr.ins = Some(rid);
            pr.del = None;
            pr.fmt_change = None;
        }
        let after_right = s.doc.insert_text(&at, &right_str, &right_props)?;
        let after_left = s.doc.insert_text(&after_right, &left_str, &left_props)?;
        s.sel = Selection::caret(after_left);
    } else {
        let p = s.doc.para_mut(f.story, &f.path)?;
        p.delete(a, b)?;
        let after_right = p.insert_text(a, &right_str, &right_props)?;
        let after_left = p.insert_text(after_right, &left_str, &left_props)?;
        s.sel = Selection::caret(Pos { off: after_left, ..f });
    }
    sel_result(s)
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use wordcraft_doc::{Document, Path, Pos, StoryRef};

    use crate::{Selection, Session};

    fn session_from(text: &str) -> Session {
        let mut s = Session::new(Document::from_text(text));
        s.sel = Selection::caret(Pos::body(0, 0));
        s
    }

    #[test]
    fn duplicate_paragraph_copies_formatting_moves_caret_and_undoes() {
        let mut s = session_from("Alpha\nBeta");
        s.sel = Selection::caret(Pos::body(0, 2));
        s.run("format.bold", &json!({"value": true})).unwrap();
        s.sel = Selection::caret(Pos::body(0, 3));

        s.run("text.duplicateParagraph", &json!({})).unwrap();
        assert_eq!(s.doc.body.len(), 3);
        assert_eq!(s.doc.para(StoryRef::Body, &Path::top(0)).map(|p| p.text.as_str()), Some("Alpha"));
        assert_eq!(s.doc.para(StoryRef::Body, &Path::top(1)).map(|p| p.text.as_str()), Some("Alpha"));
        assert_eq!(s.doc.para(StoryRef::Body, &Path::top(2)).map(|p| p.text.as_str()), Some("Beta"));
        assert_eq!(s.sel.focus, Pos::body(1, 3));

        s.run("edit.undo", &json!({})).unwrap();
        assert_eq!(s.doc.body.len(), 2);
    }

    #[test]
    fn duplicate_and_delete_paragraph_respect_track_changes() {
        let mut s = session_from("First\nSecond");
        s.run("review.trackChanges", &json!({"value": true})).unwrap();
        s.sel = Selection::caret(Pos::body(0, 1));
        s.run("text.duplicateParagraph", &json!({})).unwrap();
        assert_eq!(s.doc.body.len(), 3);
        let dup = s.doc.para(StoryRef::Body, &Path::top(1)).unwrap();
        assert!(dup.runs.iter().all(|r| r.props.ins.is_some()));
        assert!(dup.mark.ins.is_some());

        s.sel = Selection::caret(Pos::body(2, 0));
        s.run("text.deleteParagraph", &json!({})).unwrap();
        let last = s.doc.para(StoryRef::Body, &Path::top(2)).unwrap();
        assert!(last.runs.iter().all(|r| r.props.del.is_some()));
    }

    #[test]
    fn delete_paragraph_preserves_following_style_and_clears_sole_paragraph() {
        let mut s = session_from("Title\nBody");
        s.run("para.heading1", &json!({})).unwrap();
        s.sel = Selection::caret(Pos::body(0, 2));

        s.run("text.deleteParagraph", &json!({})).unwrap();
        assert_eq!(s.doc.body.len(), 1);
        let p0 = s.doc.para(StoryRef::Body, &Path::top(0)).unwrap();
        assert_eq!(p0.text, "Body");
        assert_ne!(p0.props.style.as_deref(), Some("Heading1"));

        // Deleting the sole paragraph clears its text without leaving an empty document.
        s.run("text.deleteParagraph", &json!({})).unwrap();
        assert_eq!(s.doc.body.len(), 1);
        assert_eq!(s.doc.para(StoryRef::Body, &Path::top(0)).map(|p| p.text.as_str()), Some(""));
    }

    #[test]
    fn insert_paragraph_above_and_below_do_not_split_current_line() {
        let mut s = session_from("Middle");
        s.sel = Selection::caret(Pos::body(0, 3));

        s.run("text.insertParagraphAbove", &json!({})).unwrap();
        assert_eq!(s.doc.body.len(), 2);
        assert_eq!(s.doc.para(StoryRef::Body, &Path::top(0)).map(|p| p.text.as_str()), Some(""));
        assert_eq!(s.doc.para(StoryRef::Body, &Path::top(1)).map(|p| p.text.as_str()), Some("Middle"));
        assert_eq!(s.sel.focus, Pos::body(0, 0));

        s.sel = Selection::caret(Pos::body(1, 2));
        s.run("text.insertParagraphBelow", &json!({})).unwrap();
        assert_eq!(s.doc.body.len(), 3);
        assert_eq!(s.doc.para(StoryRef::Body, &Path::top(1)).map(|p| p.text.as_str()), Some("Middle"));
        assert_eq!(s.doc.para(StoryRef::Body, &Path::top(2)).map(|p| p.text.as_str()), Some(""));
        assert_eq!(s.sel.focus, Pos::body(2, 0));
    }

    #[test]
    fn transpose_swaps_characters_mid_word_and_at_end_and_skips_objects() {
        let mut s = session_from("teh");
        s.sel = Selection::caret(Pos::body(0, 2));
        s.run("text.transpose", &json!({})).unwrap();
        assert_eq!(s.doc.para(StoryRef::Body, &Path::top(0)).map(|p| p.text.as_str()), Some("the"));
        assert_eq!(s.sel.focus, Pos::body(0, 3));

        // At end of paragraph: swaps the last two characters.
        s.run("text.transpose", &json!({})).unwrap();
        assert_eq!(s.doc.para(StoryRef::Body, &Path::top(0)).map(|p| p.text.as_str()), Some("teh"));
        assert_eq!(s.sel.focus, Pos::body(0, 3));

        // Multi-byte UTF-8 grapheme safety.
        let mut u = session_from("éa");
        u.sel = Selection::caret(Pos::body(0, "é".len()));
        u.run("text.transpose", &json!({})).unwrap();
        assert_eq!(u.doc.para(StoryRef::Body, &Path::top(0)).map(|p| p.text.as_str()), Some("aé"));
    }

    #[test]
    fn typewriter_scroll_command_toggles_and_sets_value() {
        let mut s = session_from("Line");
        assert!(!s.view.typewriter_scroll);
        assert_eq!(s.run("view.typewriterScroll", &json!({})).unwrap()["value"], true);
        assert!(s.view.typewriter_scroll);
        assert_eq!(s.run("view.typewriterScroll", &json!({"value": false})).unwrap()["value"], false);
        assert!(!s.view.typewriter_scroll);
    }
}
