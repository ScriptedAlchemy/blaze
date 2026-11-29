// Follows `src/tools/rustfmt/src/pairs.rs` at rust-lang/rust 12433c307 (MIT or Apache-2.0).

use crate::ast::{self, token};
use crate::span::Span;

use crate::config::IndentStyle;
use crate::config::lists::*;
use crate::rewrite::{Rewrite, RewriteContext, RewriteError, RewriteErrorExt, RewriteResult};
use crate::shape::Shape;
use crate::spanned::Spanned;
use crate::utils::{
    first_line_width, is_single_line, last_line_width, trimmed_last_line_width, wrap_str,
};

/// Sigils that decorate a binop pair.
#[derive(Clone, Copy)]
pub(crate) struct PairParts<'a> {
    prefix: &'a str,
    infix: &'a str,
    suffix: &'a str,
}

impl<'a> PairParts<'a> {
    pub(crate) const fn new(prefix: &'a str, infix: &'a str, suffix: &'a str) -> Self {
        Self {
            prefix,
            infix,
            suffix,
        }
    }
    pub(crate) fn infix(infix: &'a str) -> PairParts<'a> {
        PairParts {
            prefix: "",
            infix,
            suffix: "",
        }
    }
}

// Flattens a tree of pairs into a list and tries to rewrite them all at once.
// FIXME would be nice to reuse the lists API for this, but because each separator
// can be different, we can't.
pub(crate) fn rewrite_all_pairs(
    expr: &ast::Expr,
    shape: Shape,
    context: &RewriteContext<'_>,
) -> RewriteResult {
    expr.flatten(context, shape)
        .unknown_error()
        .and_then(|mut list| {
            if list.let_chain_count() > 0 && !list.can_rewrite_let_chain_single_line() {
                rewrite_pairs_multiline(&mut list, shape)
            } else {
                // First we try formatting on one line.
                rewrite_pairs_one_line(&mut list, shape)
                    .unknown_error()
                    .or_else(|_| rewrite_pairs_multiline(&mut list, shape))
            }
        })
}

// This may return a multi-line result since we allow the last expression to go
// multiline in a 'single line' formatting.
fn rewrite_pairs_one_line<T: Rewrite>(
    list: &mut PairList<'_, '_, '_, T>,
    shape: Shape,
) -> Option<String> {
    assert!(list.list.len() >= 2, "Not a pair?");

    let context = list.context;
    let mut result = String::new();
    let base_shape = shape.block();

    for (operand, s) in list.list.iter_mut().zip(list.separators.iter()) {
        if let Ok(rewrite) = operand.default(context) {
            if !is_single_line(rewrite) || result.len() > shape.width {
                return None;
            }

            result.push_str(rewrite);
            result.push(' ');
            result.push_str(s);
            result.push(' ');
        } else {
            return None;
        }
    }

    let prefix_len = result.len();
    let last = list.list.last()?.node;
    let cur_shape =
        base_shape.offset_left_opt(last_line_width(&result, context.config.tab_spaces()))?;
    let key = PairRenderKey::new(context, cur_shape);
    let attempt = list.last_inline.insert(InlineAttempt {
        key,
        result: last.rewrite_result(context, cur_shape),
    });
    let last_rewrite = attempt.result.as_ref().ok()?;
    result.push_str(last_rewrite);

    if first_line_width(&result) > shape.width {
        return None;
    }

    // Check the last expression in the list. We sometimes let this expression
    // go over multiple lines, but we check for some ugly conditions.
    if !(is_single_line(&result) || last_rewrite.starts_with('{'))
        && (last_rewrite.starts_with('(') || prefix_len > context.config.tab_spaces())
    {
        return None;
    }

    wrap_str(
        result,
        context.config.max_width(),
        context.config.tab_spaces(),
        shape,
    )
}

fn rewrite_pairs_multiline<T: Rewrite>(
    list: &mut PairList<'_, '_, '_, T>,
    shape: Shape,
) -> RewriteResult {
    let context = list.context;
    let rhs_offset = shape.rhs_overhead(context.config);
    let nested_shape = (match context.config.indent_style() {
        IndentStyle::Visual => shape.visual_indent(0),
        IndentStyle::Block => shape.block_indent(context.config.tab_spaces()),
    })
    .with_max_width(context.config)
    .sub_width(rhs_offset, list.span)?;

    let indent_str = nested_shape.indent.to_string_with_newline(context.config);
    let mut result = String::new();

    result.push_str(list.list[0].default(context)?);

    let last_index = list.list.len() - 2;
    for (index, (operand, s)) in list.list[1..]
        .iter_mut()
        .zip(list.separators.iter())
        .enumerate()
    {
        let previous = if index == last_index {
            list.last_inline.as_ref()
        } else {
            None
        };
        // The following test checks if we should keep two subexprs on the same
        // line. We do this if not doing so would create an orphan and there is
        // enough space to do so.
        let offset = if result.contains('\n') {
            0
        } else {
            shape.used_width()
        };
        if last_line_width(&result, context.config.tab_spaces()) + offset
            <= nested_shape.used_width()
        {
            // We must snuggle the next line onto the previous line to avoid an orphan.
            if let Some(line_shape) =
                shape.offset_left_opt(s.len() + 2 + trimmed_last_line_width(&result))
            {
                let fresh;
                let rewrite = match previous
                    .and_then(|attempt| attempt.reuse(context, line_shape))
                {
                    Some(result) => result,
                    None => {
                        fresh = operand.node.rewrite_result(context, line_shape);
                        &fresh
                    }
                };
                if let Ok(rewrite) = rewrite {
                    result.push(' ');
                    result.push_str(s);
                    result.push(' ');
                    result.push_str(rewrite);
                    continue;
                }
            }
        }

        match context.config.binop_separator() {
            SeparatorPlace::Back => {
                result.push(' ');
                result.push_str(s);
                result.push_str(&indent_str);
            }
            SeparatorPlace::Front => {
                result.push_str(&indent_str);
                result.push_str(s);
                result.push(' ');
            }
        }

        let retained = operand
            .default_shape
            .ok()
            .and_then(|shape| previous.and_then(|attempt| attempt.reuse(context, shape)));
        let rewrite = match retained {
            Some(result) => result.as_deref().map_err(|&err| err)?,
            None => operand.default(context)?,
        };
        result.push_str(rewrite);
    }
    Ok(result)
}

// Rewrites a single pair.
pub(crate) fn rewrite_pair<LHS, RHS>(
    lhs: &LHS,
    rhs: &RHS,
    pp: PairParts<'_>,
    context: &RewriteContext<'_>,
    shape: Shape,
    separator_place: SeparatorPlace,
) -> RewriteResult
where
    LHS: Rewrite + Spanned,
    RHS: Rewrite + Spanned,
{
    let tab_spaces = context.config.tab_spaces();
    let lhs_overhead = match separator_place {
        SeparatorPlace::Back => shape.used_width() + pp.prefix.len() + pp.infix.trim_end().len(),
        SeparatorPlace::Front => shape.used_width(),
    };
    let lhs_shape = Shape {
        width: context.budget(lhs_overhead),
        ..shape
    };
    let lhs_result = lhs
        .rewrite_result(context, lhs_shape)
        .map(|lhs_str| format!("{}{}", pp.prefix, lhs_str))?;

    // Try to put both lhs and rhs on the same line.
    let rhs_orig_result = shape
        .offset_left_opt(last_line_width(&lhs_result, tab_spaces) + pp.infix.len())
        .and_then(|s| s.sub_width_opt(pp.suffix.len()))
        .and_then(|rhs_shape| rhs.rewrite_result(context, rhs_shape).ok());

    if let Some(ref rhs_result) = rhs_orig_result {
        // If the length of the lhs is equal to or shorter than the tab width or
        // the rhs looks like block expression, we put the rhs on the same
        // line with the lhs even if the rhs is multi-lined.
        let allow_same_line = lhs_result.len() <= tab_spaces
            || rhs_result
                .lines()
                .next()
                .map(|first_line| first_line.ends_with('{'))
                .unwrap_or(false);
        if !rhs_result.contains('\n') || allow_same_line {
            let one_line_width = last_line_width(&lhs_result, tab_spaces)
                + pp.infix.len()
                + first_line_width(rhs_result)
                + pp.suffix.len();
            if one_line_width <= shape.width {
                return Ok(format!(
                    "{}{}{}{}",
                    lhs_result, pp.infix, rhs_result, pp.suffix
                ));
            }
        }
    }

    // We have to use multiple lines.
    // Re-evaluate the rhs because we have more space now:
    let mut rhs_shape = match context.config.indent_style() {
        IndentStyle::Visual => shape
            .sub_width(pp.suffix.len() + pp.prefix.len(), rhs.span())?
            .visual_indent(pp.prefix.len()),
        IndentStyle::Block => {
            // Try to calculate the initial constraint on the right hand side.
            let rhs_overhead = shape.rhs_overhead(context.config);
            Shape::indented(shape.indent.block_indent(context.config), context.config)
                .sub_width(rhs_overhead, rhs.span())?
        }
    };
    let infix = match separator_place {
        SeparatorPlace::Back => pp.infix.trim_end(),
        SeparatorPlace::Front => pp.infix.trim_start(),
    };
    if separator_place == SeparatorPlace::Front {
        rhs_shape = rhs_shape.offset_left(infix.len(), rhs.span())?;
    }
    let rhs_result = rhs.rewrite_result(context, rhs_shape)?;
    let indent_str = rhs_shape.indent.to_string_with_newline(context.config);
    let infix_with_sep = match separator_place {
        SeparatorPlace::Back => format!("{infix}{indent_str}"),
        SeparatorPlace::Front => format!("{indent_str}{infix}"),
    };
    Ok(format!(
        "{}{}{}{}",
        lhs_result, infix_with_sep, rhs_result, pp.suffix
    ))
}

// A pair which forms a tree and can be flattened (e.g., binops).
trait FlattenPair: Rewrite + Sized {
    fn flatten<'ctx, 'src, 'node>(
        &'node self,
        _: &'ctx RewriteContext<'src>,
        _: Shape,
    ) -> Option<PairList<'ctx, 'src, 'node, Self>> {
        None
    }
}

struct PairList<'ctx, 'src, 'node, T: Rewrite> {
    context: &'ctx RewriteContext<'src>,
    list: Vec<PairOperand<'node, T>>,
    separators: Vec<&'static str>,
    span: Span,
    last_inline: Option<InlineAttempt>,
}

impl<'ctx, 'src, 'node, T: Rewrite> PairList<'ctx, 'src, 'node, T> {
    fn new(context: &'ctx RewriteContext<'src>, span: Span) -> Self {
        Self {
            context,
            list: vec![],
            separators: vec![],
            span,
            last_inline: None,
        }
    }
}

/// One operand owns its default layout only if a selected candidate needs it.
struct PairOperand<'a, T: Rewrite> {
    node: &'a T,
    default_shape: Result<Shape, RewriteError>,
    default: Option<RewriteResult>,
}

impl<T: Rewrite> PairOperand<'_, T> {
    fn default(&mut self, context: &RewriteContext<'_>) -> Result<&str, RewriteError> {
        let node = self.node;
        let shape = self.default_shape;
        self.default
            .get_or_insert_with(|| shape.and_then(|shape| node.rewrite_result(context, shape)))
            .as_deref()
            .map_err(|&err| err)
    }
}

/// The request is local to one pair owner, so source, node and configuration cannot change.
/// Mutable layout inputs still belong to the key; diagnostic outputs are never reset.
#[derive(Clone, Copy, PartialEq, Eq)]
struct PairRenderKey {
    width: usize,
    block_indent: usize,
    alignment: usize,
    offset: usize,
    inside_macro: bool,
    use_block: bool,
    is_if_else_block: bool,
    is_loop_block: bool,
    force_one_line_chain: bool,
    macro_rewrite_failure: bool,
}

impl PairRenderKey {
    fn new(context: &RewriteContext<'_>, shape: Shape) -> Self {
        Self {
            width: shape.width,
            block_indent: shape.indent.block_indent,
            alignment: shape.indent.alignment,
            offset: shape.offset,
            inside_macro: context.inside_macro(),
            use_block: context.use_block.get(),
            is_if_else_block: context.is_if_else_block(),
            is_loop_block: context.is_loop_block(),
            force_one_line_chain: context.force_one_line_chain.get(),
            macro_rewrite_failure: context.macro_rewrite_failure.get(),
        }
    }
}

struct InlineAttempt {
    key: PairRenderKey,
    result: RewriteResult,
}

impl InlineAttempt {
    fn reuse(&self, context: &RewriteContext<'_>, shape: Shape) -> Option<&RewriteResult> {
        (self.key == PairRenderKey::new(context, shape)).then_some(&self.result)
    }
}

fn is_ident_or_bool_lit(expr: &ast::Expr) -> bool {
    match &expr.kind {
        ast::ExprKind::Path(None, path) if path.segments.len() == 1 => true,
        ast::ExprKind::Lit(token::Lit {
            kind: token::LitKind::Bool,
            ..
        }) => true,
        ast::ExprKind::Unary(_, expr)
        | ast::ExprKind::AddrOf(_, _, expr)
        | ast::ExprKind::Paren(expr)
        | ast::ExprKind::Try(expr) => is_ident_or_bool_lit(expr),
        _ => false,
    }
}

impl PairList<'_, '_, '_, ast::Expr> {
    fn let_chain_count(&self) -> usize {
        self.list
            .iter()
            .filter(|operand| matches!(operand.node.kind, ast::ExprKind::Let(..)))
            .count()
    }

    fn can_rewrite_let_chain_single_line(&self) -> bool {
        if self.list.len() != 2 {
            return false;
        }

        let fist_item_is_ident_or_bool_lit = is_ident_or_bool_lit(self.list[0].node);
        let second_item_is_let_chain = matches!(self.list[1].node.kind, ast::ExprKind::Let(..));

        fist_item_is_ident_or_bool_lit && second_item_is_let_chain
    }
}

impl FlattenPair for ast::Expr {
    fn flatten<'ctx, 'src, 'node>(
        &'node self,
        context: &'ctx RewriteContext<'src>,
        shape: Shape,
    ) -> Option<PairList<'ctx, 'src, 'node, ast::Expr>> {
        let top_op = match self.kind {
            ast::ExprKind::Binary(op, _, _) => op.node,
            _ => return None,
        };

        let default_shape = |node: &ast::Expr,
                             sep: usize,
                             is_first: bool|
         -> Result<Shape, RewriteError> {
            if is_first {
                return Ok(shape);
            }
            let nested_overhead = sep + 1;
            let rhs_offset = shape.rhs_overhead(context.config);
            let nested_shape = (match context.config.indent_style() {
                IndentStyle::Visual => shape.visual_indent(0),
                IndentStyle::Block => shape.block_indent(context.config.tab_spaces()),
            })
            .with_max_width(context.config)
            .sub_width(rhs_offset, node.span)?;
            let default_shape = match context.config.binop_separator() {
                SeparatorPlace::Back => nested_shape.sub_width(nested_overhead, node.span)?,
                SeparatorPlace::Front => nested_shape.offset_left(nested_overhead, node.span)?,
            };
            Ok(default_shape)
        };

        // Turn a tree of binop expressions into a list using a depth-first,
        // in-order traversal.
        let mut stack = vec![];
        let mut list = PairList::new(context, self.span());
        let mut node = self;
        loop {
            match node.kind {
                ast::ExprKind::Binary(op, ref lhs, _) if op.node == top_op => {
                    stack.push(node);
                    node = lhs;
                }
                _ => {
                    let op_len = list.separators.last().map_or(0, |s: &&str| s.len());
                    let default_shape = default_shape(node, op_len, list.list.is_empty());
                    list.list.push(PairOperand {
                        node,
                        default_shape,
                        default: None,
                    });
                    if let Some(pop) = stack.pop() {
                        match pop.kind {
                            ast::ExprKind::Binary(op, _, ref rhs) => {
                                list.separators.push(op.node.as_str());
                                node = rhs;
                            }
                            _ => unreachable!(),
                        }
                    } else {
                        break;
                    }
                }
            }
        }

        assert_eq!(list.list.len() - 1, list.separators.len());
        Some(list)
    }
}

impl FlattenPair for ast::Ty {}
impl FlattenPair for ast::Pat {}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::Cell;
    use crate::comment::recover_comment_removed;
    use crate::parse::session::ParseSess;
    use crate::shape::Indent;
    use crate::span::FileName;
    use crate::visitor::{FmtVisitor, SnippetProvider};
    use crate::{Config, ErrorKind, FormatReport};

    #[derive(Clone, Copy)]
    enum Reply {
        Single,
        Parenthesized,
        InlineError,
        Refused,
    }

    struct Counted {
        calls: Cell<usize>,
        reply: Reply,
        text: &'static str,
        effect_span: Option<Span>,
    }

    impl Rewrite for Counted {
        fn rewrite(&self, context: &RewriteContext<'_>, shape: Shape) -> Option<String> {
            self.rewrite_result(context, shape).ok()
        }

        fn rewrite_result(&self, context: &RewriteContext<'_>, shape: Shape) -> RewriteResult {
            self.calls.set(self.calls.get() + 1);
            if let Some(span) = self.effect_span {
                // Use the actual comment diagnostic and skip-range owners. Reusing this answer
                // must retain their records without either clearing or emitting them again.
                let _ = recover_comment_removed("x".to_owned(), span, context);
                context.skipped_range.borrow_mut().push((1, 2));
            }
            match self.reply {
                Reply::Single => Ok(self.text.to_owned()),
                Reply::Parenthesized if context.macro_rewrite_failure.get() => {
                    Ok("(changed\n    output)".to_owned())
                }
                Reply::Parenthesized => Ok("(b\n    c)".to_owned()),
                Reply::InlineError if shape.indent.block_indent == 0 => Err(RewriteError::Unknown),
                Reply::InlineError => Ok(self.text.to_owned()),
                Reply::Refused => Err(RewriteError::SkipFormatting),
            }
        }
    }

    fn with_context<R>(f: impl FnOnce(&RewriteContext<'_>, Span) -> R) -> Result<R, ErrorKind> {
        let mut config = Config::default();
        config.set().error_on_unformatted(true);
        let psess = ParseSess::new(&config)?;
        let text = "/* retained diagnostic */ x";
        let file = psess.source_map().new_source_file(
            // The same supported in-memory source identity as ParserBuilder's Input::Text.
            FileName::Custom("stdin".to_owned()),
            text.to_owned(),
        );
        let span = Span::with_root_ctxt(file.start_pos, file.end_position());
        let snippets = SnippetProvider::new(file.start_pos, file.end_position(), text.to_owned().into());
        let visitor = FmtVisitor::from_psess(&psess, &config, &snippets, FormatReport::new());
        Ok(f(&visitor.get_context(), span))
    }

    fn pair<'ctx, 'src, 'node>(
        context: &'ctx RewriteContext<'src>,
        left: &'node Counted,
        right: &'node Counted,
        span: Span,
    ) -> PairList<'ctx, 'src, 'node, Counted> {
        let mut list = PairList::new(context, span);
        list.list.push(PairOperand {
            node: left,
            default_shape: Ok(Shape::legacy(100, Indent::empty())),
            default: None,
        });
        list.list.push(PairOperand {
            node: right,
            default_shape: Ok(Shape { width: 94, indent: Indent::new(4, 0), offset: 2 }),
            default: None,
        });
        list.separators.push("+");
        list
    }

    #[derive(Clone, Copy)]
    struct Observation {
        left_calls: usize,
        right_calls: usize,
        output_matches: bool,
        diagnostics: usize,
        skipped: usize,
    }

    fn trial(reply: Reply) -> Result<Observation, ErrorKind> {
        with_context(|context, span| {
            let left = Counted { calls: Cell::new(0), reply: Reply::Single, text: "a", effect_span: None };
            let right = Counted { calls: Cell::new(0), reply, text: "b", effect_span: Some(span) };
            let mut list = pair(context, &left, &right, span);
            let shape = Shape::legacy(100, Indent::empty());
            let result = rewrite_pairs_one_line(&mut list, shape)
                .map(Ok)
                .unwrap_or_else(|| rewrite_pairs_multiline(&mut list, shape));
            let output_matches = match (reply, result) {
                (Reply::Single, Ok(text)) => text == "a + b",
                (Reply::Parenthesized, Ok(text)) => text == "a + (b\n    c)",
                (Reply::InlineError, Ok(text)) => text == "a\n    + b",
                (Reply::Refused, Err(RewriteError::SkipFormatting)) => true,
                _ => false,
            };
            Observation {
                left_calls: left.calls.get(),
                right_calls: right.calls.get(),
                output_matches,
                diagnostics: context.report.warning_count(),
                skipped: context.skipped_range.borrow().len(),
            }
        })
    }

    fn observations() -> Result<[Observation; 4], ErrorKind> {
        Ok([
            trial(Reply::Single)?,
            trial(Reply::Parenthesized)?,
            trial(Reply::InlineError)?,
            trial(Reply::Refused)?,
        ])
    }

    fn requested_work(observed: &[Observation; 4]) -> bool {
        observed.iter().zip([1, 1, 2, 2]).all(|(row, right)| {
            row.left_calls == 1 && row.right_calls == right && row.output_matches
                && row.diagnostics == right && row.skipped == right
        })
    }

    fn changed_inputs(forge_request: bool) -> Result<bool, ErrorKind> {
        with_context(|context, span| {
            let left = Counted { calls: Cell::new(0), reply: Reply::Single, text: "a", effect_span: None };
            let right = Counted { calls: Cell::new(0), reply: Reply::Parenthesized, text: "b", effect_span: Some(span) };
            let mut list = pair(context, &left, &right, span);
            let shape = Shape::legacy(100, Indent::empty());
            if rewrite_pairs_one_line(&mut list, shape).is_some() { return false; }
            let inline = Shape { width: 96, offset: 4, ..shape };
            let Some(attempt) = list.last_inline.as_ref() else { return false; };
            if attempt.reuse(context, inline).is_none() { return false; }
            for different in [
                Shape { width: 95, ..inline },
                Shape { indent: Indent::new(4, 0), ..inline },
                Shape { indent: Indent::new(0, 1), ..inline },
                Shape { offset: 5, ..inline },
            ] {
                if attempt.reuse(context, different).is_some() { return false; }
            }
            for flag in [
                context.inside_macro.as_ref(), &context.use_block, &context.is_if_else_block,
                &context.is_loop_block, &context.force_one_line_chain, &context.macro_rewrite_failure,
            ] {
                flag.set(true);
                let reused = attempt.reuse(context, inline).is_some();
                flag.set(false);
                if reused { return false; }
            }
            context.macro_rewrite_failure.set(true);
            if forge_request {
                if let Some(attempt) = list.last_inline.as_mut() {
                    attempt.key = PairRenderKey::new(context, inline);
                }
            }
            let result = rewrite_pairs_multiline(&mut list, shape);
            matches!(result, Ok(text) if text == "a + (changed\n    output)")
                && left.calls.get() == 1 && right.calls.get() == 2
                && context.report.warning_count() == 2 && context.skipped_range.borrow().len() == 2
        })
    }

    /// The invariant: a pair evaluates only requested operand shapes, reuses an identical
    /// final-inline request once, and retains every requested diagnostic and skipped range.
    #[test]
    fn pair_layouts_evaluate_each_needed_shape_once() -> Result<(), ErrorKind> {
        assert!(requested_work(&observations()?));
        Ok(())
    }

    #[test]
    fn retained_pair_answers_require_the_same_layout_inputs() -> Result<(), ErrorKind> {
        assert!(changed_inputs(false)?);
        Ok(())
    }

    #[test]
    fn the_oracle_catches_eager_repeated_and_missing_pair_work() -> Result<(), ErrorKind> {
        let actual = observations()?;
        for mutation in 0..5 {
            let mut changed = actual;
            match mutation {
                0 => changed[0].right_calls += 1,
                1 => changed[0].right_calls = 0,
                2 => changed[0].output_matches = false,
                3 => changed[0].diagnostics = 0,
                _ => changed[0].skipped = 0,
            }
            assert!(!requested_work(&changed));
        }
        assert!(!changed_inputs(true)?);
        Ok(())
    }
}
