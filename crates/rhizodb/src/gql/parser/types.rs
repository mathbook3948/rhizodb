use super::ParseResult;
use super::Parser;
use crate::gql::ast::TypeExpr;
use crate::gql::ast::TypeMember;
use crate::gql::ast::ValueType;
use crate::gql::ast::VectorType;
use crate::gql::error::SyntaxError;
use crate::gql::error::SyntaxErrorKind;
use crate::gql::lexer::Punct;
use crate::gql::lexer::TokenKind;
use crate::vector::CoordinateType;
use crate::vector::MAX_VECTOR_DIMENSION;

const NAMES: [(&[&str], ValueType); 34] = [
    (&["BOOLEAN"], ValueType::Boolean),
    (&["BOOL"], ValueType::Boolean),
    (&["STRING"], ValueType::String),
    (&["VARCHAR"], ValueType::String),
    (&["INTEGER"], ValueType::Integer),
    (&["INT"], ValueType::Integer),
    (&["INT64"], ValueType::Integer),
    (&["INTEGER64"], ValueType::Integer),
    (&["SIGNED", "INTEGER"], ValueType::Integer),
    (&["FLOAT"], ValueType::Float),
    (&["FLOAT64"], ValueType::Float),
    (&["DOUBLE"], ValueType::Float),
    (&["DATE"], ValueType::Date),
    (&["LOCAL", "TIME"], ValueType::LocalTime),
    (&["TIME", "WITHOUT", "TIME", "ZONE"], ValueType::LocalTime),
    (&["ZONED", "TIME"], ValueType::ZonedTime),
    (&["TIME", "WITH", "TIME", "ZONE"], ValueType::ZonedTime),
    (&["LOCAL", "DATETIME"], ValueType::LocalDateTime),
    (
        &["TIMESTAMP", "WITHOUT", "TIME", "ZONE"],
        ValueType::LocalDateTime,
    ),
    (&["ZONED", "DATETIME"], ValueType::ZonedDateTime),
    (
        &["TIMESTAMP", "WITH", "TIME", "ZONE"],
        ValueType::ZonedDateTime,
    ),
    (&["DURATION"], ValueType::Duration),
    (&["POINT"], ValueType::Point),
    (&["UUID"], ValueType::Uuid),
    (&["BYTES"], ValueType::Bytes),
    (&["MAP"], ValueType::Map),
    (&["RECORD"], ValueType::Map),
    (&["NODE"], ValueType::Node),
    (&["VERTEX"], ValueType::Node),
    (&["RELATIONSHIP"], ValueType::Relationship),
    (&["EDGE"], ValueType::Relationship),
    (&["PATH"], ValueType::Path),
    (&["NULL"], ValueType::Null),
    (&["NOTHING"], ValueType::Nothing),
];

impl Parser {
    pub(super) fn type_expr(&mut self) -> ParseResult<TypeExpr> {
        let pipes = self.label_pipe_allowed();
        let mut members = self.nested(Self::type_term)?;
        while pipes && self.at_punct(Punct::Pipe) && !self.punct_at(1, Punct::Pipe) {
            self.pos += 1;
            members.extend(self.nested(Self::type_term)?);
        }
        Ok(TypeExpr { members })
    }

    fn type_term(&mut self) -> ParseResult<Vec<TypeMember>> {
        let mut members = if self.at_keyword("ANY") && self.punct_at(1, Punct::Lt) {
            self.pos += 2;
            let inner = self.pipe_ending(None, Self::type_expr)?;
            self.expect_punct(Punct::Gt)?;
            inner.members
        } else {
            vec![TypeMember {
                value_type: self.value_type()?,
                not_null: false,
            }]
        };
        while self.at_keyword("LIST") || self.at_keyword("ARRAY") {
            self.deepen()?;
            self.pos += 1;
            members = vec![TypeMember {
                value_type: ValueType::List(Box::new(TypeExpr { members })),
                not_null: false,
            }];
        }
        if self.at_keyword("NOT") && self.keyword_at(1, "NULL") {
            self.pos += 2;
            for member in &mut members {
                member.not_null = true;
            }
        }
        Ok(members)
    }

    pub(super) fn value_type(&mut self) -> ParseResult<ValueType> {
        if (self.at_keyword("LIST") || self.at_keyword("ARRAY")) && self.punct_at(1, Punct::Lt) {
            self.pos += 2;
            let inner = self.pipe_ending(None, Self::type_expr)?;
            self.expect_punct(Punct::Gt)?;
            return Ok(ValueType::List(Box::new(inner)));
        }
        self.named_type()
    }

    #[inline(never)]
    fn named_type(&mut self) -> ParseResult<ValueType> {
        if self.eat_keyword("ANY") {
            if self.eat_keyword("NODE") || self.eat_keyword("VERTEX") {
                return Ok(ValueType::Node);
            }
            if self.eat_keyword("EDGE") || self.eat_keyword("RELATIONSHIP") {
                return Ok(ValueType::Relationship);
            }
            self.eat_keyword("VALUE");
            return Ok(ValueType::Any);
        }
        if self.eat_keyword("VECTOR") {
            return self.vector_type();
        }
        for (words, value_type) in NAMES {
            if words
                .iter()
                .enumerate()
                .all(|(ahead, word)| self.keyword_at(ahead, word))
            {
                self.pos += words.len();
                return Ok(value_type);
            }
        }
        Err(self.unexpected())
    }

    fn vector_type(&mut self) -> ParseResult<ValueType> {
        let mut coordinate = None;
        let mut dimension = None;
        if self.eat_punct(Punct::Lt) {
            coordinate = Some(self.coordinate_name()?);
            self.expect_punct(Punct::Gt)?;
        }
        if self.eat_punct(Punct::LParen) {
            let at = self.offset();
            dimension = match self.kind_at(0) {
                Some(TokenKind::Integer(value)) => usize::try_from(*value)
                    .ok()
                    .filter(|value| (1..=MAX_VECTOR_DIMENSION).contains(value)),
                _ => None,
            };
            if dimension.is_none() {
                return Err(SyntaxError::new(at, SyntaxErrorKind::UnexpectedToken));
            }
            self.pos += 1;
            if coordinate.is_none() && self.eat_punct(Punct::Comma) {
                coordinate = Some(self.coordinate_name()?);
            }
            self.expect_punct(Punct::RParen)?;
        }
        Ok(ValueType::Vector(VectorType {
            coordinate,
            dimension,
        }))
    }

    pub(super) fn coordinate_name(&mut self) -> ParseResult<CoordinateType> {
        let start = self.offset();
        let mut words = Vec::new();
        while let Some(TokenKind::Word {
            text,
            quoted: false,
        }) = self.kind_at(0)
        {
            words.push(text.clone());
            self.pos += 1;
        }
        if let [.., not, null] = words.as_slice()
            && not.eq_ignore_ascii_case("NOT")
            && null.eq_ignore_ascii_case("NULL")
        {
            words.truncate(words.len() - 2);
        }
        CoordinateType::from_name(&words.join(" "))
            .ok_or_else(|| SyntaxError::new(start, SyntaxErrorKind::UnexpectedToken))
    }
}
