use super::ParseResult;
use super::Parser;
use crate::gql::ast::Direction;
use crate::gql::ast::Expr;
use crate::gql::ast::Group;
use crate::gql::ast::Length;
use crate::gql::ast::Name;
use crate::gql::ast::NodePattern;
use crate::gql::ast::PatternElement;
use crate::gql::ast::PatternPart;
use crate::gql::ast::PatternStep;
use crate::gql::ast::Properties;
use crate::gql::ast::RelationshipPattern;
use crate::gql::ast::Selector;
use crate::gql::error::SyntaxError;
use crate::gql::error::SyntaxErrorKind;
use crate::gql::lexer::Punct;
use crate::gql::lexer::TokenKind;
use crate::gql::visit::any_expr;

impl Parser {
    pub(super) fn pattern_parts(&mut self) -> ParseResult<Vec<PatternPart>> {
        self.comma_separated(Self::pattern_part)
    }

    /// Pattern parts that a match reads, which may each select the shortest of their matches.
    pub(super) fn matched_pattern_parts(&mut self) -> ParseResult<MatchedParts> {
        let mut filtered_first = Vec::new();
        let parts = self.comma_separated(|parser| {
            let (part, wrapped) = parser.part(true)?;
            if let Some(at) = wrapped {
                let relationship = part.element.steps.first().map(|step| &step.relationship);
                filtered_first.push(FilteredFirst {
                    at,
                    names: part
                        .path_variable
                        .iter()
                        .chain(relationship.and_then(|relationship| relationship.variable.as_ref()))
                        .cloned()
                        .collect(),
                });
            }
            Ok(part)
        })?;
        Ok(MatchedParts {
            parts,
            filtered_first,
        })
    }

    pub(super) fn pattern_part(&mut self) -> ParseResult<PatternPart> {
        self.part(false).map(|(part, _)| part)
    }

    fn part(&mut self, selects: bool) -> ParseResult<(PatternPart, Option<usize>)> {
        let path_variable = if self.at_word() && self.punct_at(1, Punct::Eq) {
            let name = self.name()?;
            self.pos += 1;
            Some(name)
        } else {
            None
        };
        let at = self.offset();
        let selector = self.selector();
        let element = match selector {
            Some(_) if !selects => {
                return Err(SyntaxError::new(at, SyntaxErrorKind::UnexpectedToken));
            }
            Some((_, wrapped)) => self.selected_element(wrapped)?,
            None if self.at_keyword("SHORTEST")
                || self.at_word() && self.punct_at(1, Punct::LParen) =>
            {
                return Err(self.unsupported());
            }
            None => self.pattern_element()?,
        };
        if selector.is_some() && !selects_shortest(&element) {
            return Err(SyntaxError::new(at, SyntaxErrorKind::UnsupportedFeature));
        }
        let wrapped = selector.and_then(|(_, wrapped)| wrapped.then_some(at));
        let part = PatternPart {
            path_variable,
            selector: selector.map(|(selector, _)| selector),
            element,
        };
        Ok((part, wrapped))
    }

    fn selector(&mut self) -> Option<(Selector, bool)> {
        let (selector, length, wrapped) =
            if self.keyword_at(1, "SHORTEST") && self.at_keyword("ANY") {
                (Selector::AnyShortest, 2, false)
            } else if self.keyword_at(1, "SHORTEST") && self.at_keyword("ALL") {
                (Selector::AllShortest, 2, false)
            } else if self.at_keyword("shortestPath") && self.punct_at(1, Punct::LParen) {
                (Selector::AnyShortest, 2, true)
            } else if self.at_keyword("allShortestPaths") && self.punct_at(1, Punct::LParen) {
                (Selector::AllShortest, 2, true)
            } else {
                return None;
            };
        self.pos += length;
        Some((selector, wrapped))
    }

    fn selected_element(&mut self, wrapped: bool) -> ParseResult<PatternElement> {
        if self.at_word() {
            return Err(self.unsupported());
        }
        let element = self.pattern_element()?;
        if wrapped {
            self.expect_punct(Punct::RParen)?;
        }
        Ok(element)
    }

    pub(super) fn pattern_element(&mut self) -> ParseResult<PatternElement> {
        let start = if self.at_group() {
            implied_node()
        } else {
            self.node_pattern()?
        };
        let mut steps = Vec::new();
        loop {
            let relationship = if self.at_group() {
                self.group()?
            } else if [Punct::Minus, Punct::Lt, Punct::Tilde]
                .iter()
                .any(|punct| self.at_punct(*punct))
            {
                self.relationship_pattern()?
            } else {
                break;
            };
            let node = if relationship.group.is_some() && !self.at_node() {
                if [Punct::Minus, Punct::Lt, Punct::Tilde]
                    .iter()
                    .any(|punct| self.at_punct(*punct))
                {
                    return Err(self.unexpected());
                }
                implied_node()
            } else {
                self.node_pattern()?
            };
            steps.push(PatternStep { relationship, node });
        }
        Ok(PatternElement { start, steps })
    }

    fn at_group(&self) -> bool {
        self.at_punct(Punct::LParen) && self.punct_at(1, Punct::LParen)
    }

    fn at_node(&self) -> bool {
        self.at_punct(Punct::LParen) && !self.punct_at(1, Punct::LParen)
    }

    fn group(&mut self) -> ParseResult<RelationshipPattern> {
        self.expect_punct(Punct::LParen)?;
        let (near, mut relationship, far, filter) = self.conjoined(Self::group_parts)?;
        self.expect_punct(Punct::RParen)?;
        let Some(length) = self.quantifier()? else {
            return Err(self.unsupported());
        };
        relationship.length = Some(length);
        relationship.group = Some(Box::new(Group { near, far, filter }));
        Ok(relationship)
    }

    fn group_parts(
        &mut self,
    ) -> ParseResult<(NodePattern, RelationshipPattern, NodePattern, Option<Expr>)> {
        let near = self.node_pattern()?;
        let at = self.offset();
        if ![Punct::Minus, Punct::Lt, Punct::Tilde]
            .iter()
            .any(|punct| self.at_punct(*punct))
        {
            return Err(self.unsupported());
        }
        let relationship = self.relationship_pattern()?;
        if relationship.length.is_some() {
            return Err(SyntaxError::new(
                at,
                SyntaxErrorKind::InvalidRelationshipPattern,
            ));
        }
        let far = self.node_pattern()?;
        if !self.at_keyword("WHERE") && !self.at_punct(Punct::RParen) {
            return Err(self.unsupported());
        }
        let filter = if self.eat_keyword("WHERE") {
            Some(self.conjunct(Self::predicate)?)
        } else {
            None
        };
        Ok((near, relationship, far, filter))
    }

    pub(super) fn map_entries(&mut self) -> ParseResult<Vec<(Name, Expr)>> {
        self.expect_punct(Punct::LBrace)?;
        if self.eat_punct(Punct::RBrace) {
            return Ok(Vec::new());
        }
        let entries = self.comma_separated(|parser| {
            let key = parser.name()?;
            parser.expect_punct(Punct::Colon)?;
            let value = parser.expression()?;
            Ok((key, value))
        })?;
        self.expect_punct(Punct::RBrace)?;
        Ok(entries)
    }

    pub(super) fn at_word(&self) -> bool {
        matches!(self.kind_at(0), Some(TokenKind::Word { .. }))
    }

    fn node_pattern(&mut self) -> ParseResult<NodePattern> {
        self.expect_punct(Punct::LParen)?;
        let variable = self.element_variable()?;
        let labels = self.pattern_labels(true)?;
        let properties = self.properties()?;
        let filter = self.element_filter(properties.is_some())?;
        self.expect_punct(Punct::RParen)?;
        Ok(NodePattern {
            variable,
            labels,
            properties,
            filter,
        })
    }

    fn element_variable(&mut self) -> ParseResult<Option<Name>> {
        let variable_named_is = self.keyword_at(1, "IS") && self.label_starts_at(2);
        let starts_labels = self.at_keyword("IS") && !variable_named_is && self.label_starts_at(1);
        let starts_filter = self.at_keyword("WHERE")
            && !self.punct_at(1, Punct::RParen)
            && !self.punct_at(1, Punct::RBracket)
            && !self.punct_at(1, Punct::Colon)
            && !self.punct_at(1, Punct::LBrace)
            && !self.keyword_at(1, "IS")
            && !matches!(self.kind_at(1), Some(TokenKind::Parameter(_)));
        if self.at_word() && !starts_labels && !starts_filter {
            Ok(Some(self.name()?))
        } else {
            Ok(None)
        }
    }

    fn element_filter(&mut self, has_properties: bool) -> ParseResult<Option<Expr>> {
        if !self.at_keyword("WHERE") {
            return Ok(None);
        }
        if has_properties {
            return Err(self.unexpected());
        }
        self.pos += 1;
        Ok(Some(self.conjunct(Self::predicate)?))
    }

    fn properties(&mut self) -> ParseResult<Option<Properties>> {
        if self.at_punct(Punct::LBrace) {
            return Ok(Some(Properties::Map(self.map_entries()?)));
        }
        if let Some(TokenKind::Parameter(name)) = self.kind_at(0) {
            let name = Name::new(name.as_str());
            self.pos += 1;
            return Ok(Some(Properties::Parameter(name)));
        }
        Ok(None)
    }

    fn relationship_pattern(&mut self) -> ParseResult<RelationshipPattern> {
        let points_left = self.eat_punct(Punct::Lt);
        let undirected = self.eat_punct(Punct::Tilde);
        if !undirected {
            self.expect_punct(Punct::Minus)?;
        }
        let mut relationship = RelationshipPattern {
            variable: None,
            labels: None,
            length: None,
            properties: None,
            filter: None,
            direction: Direction::Any,
            group: None,
        };
        if self.eat_punct(Punct::LBracket) {
            self.relationship_detail(&mut relationship)?;
            self.expect_punct(Punct::RBracket)?;
            self.expect_punct(if undirected {
                Punct::Tilde
            } else {
                Punct::Minus
            })?;
        } else if !undirected {
            self.eat_punct(Punct::Minus);
        }
        let arrow = self.offset();
        let points_right = self.eat_punct(Punct::Gt);
        relationship.direction = match (undirected, points_left, points_right) {
            (false, false, true) => Direction::Outgoing,
            (false, true, false) => Direction::Incoming,
            (false, true, true) => Direction::IncomingOrOutgoing,
            (false, false, false) => Direction::Any,
            (true, false, false) => Direction::Undirected,
            (true, true, false) => Direction::IncomingOrUndirected,
            (true, false, true) => Direction::UndirectedOrOutgoing,
            (true, true, true) => {
                return Err(SyntaxError::new(arrow, SyntaxErrorKind::UnexpectedToken));
            }
        };
        let at = self.offset();
        if let Some(length) = self.quantifier()? {
            if relationship.length.is_some() {
                return Err(SyntaxError::new(
                    at,
                    SyntaxErrorKind::InvalidRelationshipPattern,
                ));
            }
            relationship.length = Some(length);
        }
        Ok(relationship)
    }

    fn quantifier(&mut self) -> ParseResult<Option<Length>> {
        if self.eat_punct(Punct::Plus) {
            return Ok(Some(Length {
                min: Some(1),
                max: None,
            }));
        }
        if self.eat_punct(Punct::Star) {
            return Ok(Some(Length {
                min: Some(0),
                max: None,
            }));
        }
        if !self.eat_punct(Punct::LBrace) {
            return Ok(None);
        }
        let min = self.integer_bound()?;
        let length = if self.eat_punct(Punct::Comma) {
            let min = min.unwrap_or(0);
            let at = self.offset();
            let max = self.integer_bound()?;
            if max.is_some_and(|max| max < min) {
                return Err(SyntaxError::new(
                    at,
                    SyntaxErrorKind::InvalidRelationshipPattern,
                ));
            }
            Length {
                min: Some(min),
                max,
            }
        } else if min.is_some() {
            Length { min, max: min }
        } else {
            return Err(self.invalid_relationship_pattern());
        };
        self.expect_punct(Punct::RBrace)?;
        Ok(Some(length))
    }

    fn relationship_detail(&mut self, relationship: &mut RelationshipPattern) -> ParseResult<()> {
        relationship.variable = self.element_variable()?;
        relationship.labels = self.pattern_labels(false)?;
        if self.eat_punct(Punct::Star) {
            relationship.length = Some(self.length_bounds()?);
        } else if self.at_punct(Punct::DotDot)
            || matches!(self.kind_at(0), Some(TokenKind::Integer(_)))
        {
            return Err(self.invalid_relationship_pattern());
        }
        relationship.properties = self.properties()?;
        if relationship.length.is_some() && self.at_keyword("WHERE") {
            return Err(self.invalid_relationship_pattern());
        }
        relationship.filter = self.element_filter(relationship.properties.is_some())?;
        Ok(())
    }

    fn length_bounds(&mut self) -> ParseResult<Length> {
        let min = self.integer_bound()?;
        Ok(if self.eat_punct(Punct::DotDot) {
            Length {
                min,
                max: self.integer_bound()?,
            }
        } else {
            Length { min, max: min }
        })
    }

    fn integer_bound(&mut self) -> ParseResult<Option<u64>> {
        if self.at_punct(Punct::Minus) {
            return Err(self.invalid_relationship_pattern());
        }
        Ok(if let Some(TokenKind::Integer(bound)) = self.kind_at(0) {
            let bound = *bound;
            self.pos += 1;
            Some(bound)
        } else {
            None
        })
    }

    fn invalid_relationship_pattern(&self) -> SyntaxError {
        SyntaxError::new(self.offset(), SyntaxErrorKind::InvalidRelationshipPattern)
    }

    pub(super) fn relationship_starts_at(&self, index: usize) -> bool {
        let kind_at = |ahead: usize| self.tokens.get(index + ahead).map(|token| &token.kind);
        let is = |ahead: usize, punct: Punct| kind_at(ahead) == Some(&TokenKind::Punct(punct));
        let touches_next = |ahead: usize| {
            matches!(
                (self.tokens.get(index + ahead), self.tokens.get(index + ahead + 1)),
                (Some(left), Some(right)) if left.end == right.start
            )
        };
        if is(0, Punct::Tilde) || (is(0, Punct::Lt) && is(1, Punct::Tilde)) {
            return true;
        }
        if is(0, Punct::Minus) {
            return is(1, Punct::LBracket)
                || (touches_next(0) && (is(1, Punct::Minus) || is(1, Punct::Gt)));
        }
        is(0, Punct::Lt)
            && is(1, Punct::Minus)
            && touches_next(0)
            && (is(2, Punct::Minus) || is(2, Punct::LBracket))
    }
}

#[cfg(test)]
#[path = "pattern.test.rs"]
mod tests;

fn implied_node() -> NodePattern {
    NodePattern {
        variable: None,
        labels: None,
        properties: None,
        filter: None,
    }
}

fn selects_shortest(element: &PatternElement) -> bool {
    let [step] = element.steps.as_slice() else {
        return false;
    };
    let Some(length) = step.relationship.length else {
        return false;
    };
    let min = length.min.unwrap_or(1);
    let returns = element.start.variable.is_some() && element.start.variable == step.node.variable;
    min <= 1 && !(returns && min > 0)
}

/// The pattern parts of a match, with the names its `WHERE` may not read: the path and
/// relationship variables of each part that selects with Cypher's `shortestPath` or
/// `allShortestPaths`. Neo4j applies such a `WHERE` to the walks before it chooses the shortest,
/// while this search chooses first, so a `WHERE` that reads the walk would quietly give other
/// rows. `ANY SHORTEST` and `ALL SHORTEST` choose first in GQL too.
pub(super) struct MatchedParts {
    pub(super) parts: Vec<PatternPart>,
    filtered_first: Vec<FilteredFirst>,
}

struct FilteredFirst {
    at: usize,
    names: Vec<Name>,
}

impl MatchedParts {
    /// Fails at the selector of the first part whose path or relationships `filter` reads.
    pub(super) fn check(&self, filter: Option<&Expr>) -> ParseResult<()> {
        let Some(filter) = filter else {
            return Ok(());
        };
        for part in &self.filtered_first {
            if any_expr(
                filter,
                &mut |expr| matches!(expr, Expr::Variable(name) if part.names.contains(name)),
            ) {
                return Err(SyntaxError::new(
                    part.at,
                    SyntaxErrorKind::UnsupportedFeature,
                ));
            }
        }
        Ok(())
    }
}
