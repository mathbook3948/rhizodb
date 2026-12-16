use super::ParseResult;
use super::Parser;
use crate::gql::ast::Direction;
use crate::gql::ast::Expr;
use crate::gql::ast::Length;
use crate::gql::ast::Name;
use crate::gql::ast::NodePattern;
use crate::gql::ast::PatternElement;
use crate::gql::ast::PatternPart;
use crate::gql::ast::PatternStep;
use crate::gql::ast::Properties;
use crate::gql::ast::RelationshipPattern;
use crate::gql::error::SyntaxError;
use crate::gql::error::SyntaxErrorKind;
use crate::gql::lexer::Punct;
use crate::gql::lexer::TokenKind;

impl Parser {
    pub(super) fn pattern_parts(&mut self) -> ParseResult<Vec<PatternPart>> {
        self.comma_separated(Self::pattern_part)
    }

    pub(super) fn pattern_part(&mut self) -> ParseResult<PatternPart> {
        let path_variable = if self.at_word() && self.punct_at(1, Punct::Eq) {
            let name = self.name()?;
            self.pos += 1;
            Some(name)
        } else {
            None
        };
        if self.at_word() && self.punct_at(1, Punct::LParen) {
            return Err(self.unsupported());
        }
        let element = self.pattern_element()?;
        Ok(PatternPart {
            path_variable,
            element,
        })
    }

    pub(super) fn pattern_element(&mut self) -> ParseResult<PatternElement> {
        let start = self.node_pattern()?;
        let mut steps = Vec::new();
        while [Punct::Minus, Punct::Lt, Punct::Tilde]
            .iter()
            .any(|punct| self.at_punct(*punct))
        {
            let relationship = self.relationship_pattern()?;
            let node = self.node_pattern()?;
            steps.push(PatternStep { relationship, node });
        }
        Ok(PatternElement { start, steps })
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
        self.expect_punct(Punct::RParen)?;
        Ok(NodePattern {
            variable,
            labels,
            properties,
        })
    }

    fn element_variable(&mut self) -> ParseResult<Option<Name>> {
        let variable_named_is = self.keyword_at(1, "IS") && self.label_starts_at(2);
        let starts_labels = self.at_keyword("IS") && !variable_named_is && self.label_starts_at(1);
        if self.at_word() && !starts_labels {
            Ok(Some(self.name()?))
        } else {
            Ok(None)
        }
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
            direction: Direction::Any,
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
