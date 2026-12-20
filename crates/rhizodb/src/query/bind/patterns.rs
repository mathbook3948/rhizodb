use crate::error::Error;
use crate::error::ErrorKind;
use crate::gql::ast;
use crate::gql::ast::Direction;
use crate::gql::ast::LabelQuantifier;
use crate::gql::error::SyntaxErrorKind;
use crate::query::orient;
use crate::query::plan::Expr;
use crate::query::plan::Hops;
use crate::query::plan::IdStart;
use crate::query::plan::Labels;
use crate::query::plan::MatchClause;
use crate::query::plan::NodePattern;
use crate::query::plan::PatternPart;
use crate::query::plan::ReadClause;
use crate::query::plan::RelationshipPattern;
use crate::query::plan::Slot;
use crate::query::plan::Step;
use crate::query::seek;
use crate::query::shape::Shape;

use super::Binder;
use super::Kind;
use super::Mode;
use super::PatternUse;
use super::Scope;
use super::error;
use super::free::free_variables;

#[derive(Default)]
pub(super) struct MatchPatterns {
    parts: Vec<PatternPart>,
    firsts: Vec<usize>,
    pub(super) introduced: Vec<Slot>,
}

pub(super) fn pattern_variables(element: &ast::PatternElement) -> impl Iterator<Item = &ast::Name> {
    element.start.variable.iter().chain(
        element
            .steps
            .iter()
            .flat_map(|step| step.relationship.variable.iter().chain(&step.node.variable)),
    )
}

fn has_filters(element: &ast::PatternElement) -> bool {
    element.start.filter.is_some()
        || element
            .steps
            .iter()
            .any(|step| step.node.filter.is_some() || step.relationship.filter.is_some())
}

pub(super) fn with_element_filters(
    parts: &[ast::PatternPart],
    filter: Option<&ast::Expr>,
    scope: &Scope,
    hidden: &[&str],
) -> Result<Option<ast::Expr>, Error> {
    let mut conditions: Vec<ast::Expr> = filter.into_iter().cloned().collect();
    let others: Vec<&str> = parts
        .iter()
        .flat_map(|part| pattern_variables(&part.element).chain(&part.path_variable))
        .map(|name| name.0.as_str())
        .filter(|name| scope.get(name).is_none())
        .chain(hidden.iter().copied())
        .collect();
    for part in parts {
        let element = &part.element;
        let nodes =
            std::iter::once(&element.start).chain(element.steps.iter().map(|step| &step.node));
        let mut found = Vec::new();
        for node in nodes {
            if let Some(predicate) = &node.filter {
                found.push((node.variable.as_ref(), predicate, None));
            }
        }
        for step in &element.steps {
            let relationship = &step.relationship;
            if let Some(predicate) = &relationship.filter {
                found.push((
                    relationship.variable.as_ref(),
                    predicate,
                    relationship.length,
                ));
            }
        }
        if found.is_empty() {
            continue;
        }
        if part.selector.is_some() {
            return Err(error(
                ErrorKind::Syntax(SyntaxErrorKind::UnsupportedFeature),
                "a WHERE inside an element of a shortest path pattern is not supported",
            ));
        }
        for (own, predicate, length) in found {
            let own = own.map(|name| name.0.as_str());
            if let Some(other) = free_variables(predicate)
                .into_iter()
                .find(|name| Some(*name) != own && others.contains(name))
            {
                return Err(error(
                    ErrorKind::UndefinedVariable,
                    format!(
                        "a WHERE inside a pattern element reads only its own element, not `{other}`"
                    ),
                ));
            }
            conditions.push(match (length, own) {
                (None, _) => predicate.clone(),
                (Some(_), Some(own)) => ast::Expr::ListPredicate(ast::ListPredicate {
                    quantifier: ast::Quantifier::All,
                    variable: ast::Name::new(own),
                    source: Box::new(ast::Expr::Variable(ast::Name::new(own))),
                    predicate: Box::new(predicate.clone()),
                }),
                (Some(_), None) => {
                    return Err(error(
                        ErrorKind::Syntax(SyntaxErrorKind::UnsupportedFeature),
                        "a WHERE inside a quantified relationship needs a variable for it",
                    ));
                }
            });
        }
    }
    Ok(conditions.into_iter().reduce(|lhs, rhs| ast::Expr::Binary {
        op: ast::BinaryOp::And,
        lhs: Box::new(lhs),
        rhs: Box::new(rhs),
    }))
}

impl Binder<'_> {
    pub(super) fn match_patterns(
        &mut self,
        parts: &[ast::PatternPart],
        scope: &mut Scope,
    ) -> Result<MatchPatterns, Error> {
        let mut bound = MatchPatterns::default();
        for part in parts {
            bound.firsts.push(bound.introduced.len());
            let part = self.pattern_part(part, scope, PatternUse::Match, &mut bound.introduced)?;
            bound.parts.push(part);
        }
        Ok(bound)
    }

    pub(super) fn matched(
        &mut self,
        optional: bool,
        bound: MatchPatterns,
        filter: Option<&ast::Expr>,
        scope: &Scope,
    ) -> Result<ReadClause, Error> {
        let MatchPatterns {
            parts: mut patterns,
            firsts,
            introduced,
        } = bound;
        let filter = filter
            .map(|filter| self.filter(filter, scope, &mut Mode::Plain))
            .transpose()?;
        for (part, first) in patterns.iter_mut().zip(firsts) {
            orient::orient(part, |part| {
                seek::derive(part, filter.as_ref(), &introduced[first..])
            });
        }
        let by_id = match patterns.as_slice() {
            [part] => {
                seek::start_by_id(part, filter.as_ref(), &introduced).map(|(value, filter)| {
                    let mut bound = part.clone();
                    bound.start.bound = true;
                    bound.seeks = Vec::new();
                    bound.others = Vec::new();
                    Box::new(IdStart {
                        value,
                        clause: MatchClause {
                            optional,
                            patterns: vec![bound],
                            filter,
                            introduced: introduced.clone(),
                            by_id: None,
                        },
                    })
                })
            }
            _ => None,
        };
        Ok(ReadClause::Match(MatchClause {
            optional,
            patterns,
            filter,
            introduced,
            by_id,
        }))
    }

    pub(super) fn pattern_part(
        &mut self,
        part: &ast::PatternPart,
        scope: &mut Scope,
        usage: PatternUse,
        introduced: &mut Vec<Slot>,
    ) -> Result<PatternPart, Error> {
        if let Some(path) = &part.path_variable
            && scope.get(&path.0).is_some()
        {
            return Err(error(
                ErrorKind::VariableAlreadyBound,
                format!("variable `{}` is already bound", path.0),
            ));
        }
        if matches!(usage, PatternUse::Create | PatternUse::Merge) && has_filters(&part.element) {
            return Err(error(
                ErrorKind::Syntax(SyntaxErrorKind::UnexpectedToken),
                "a pattern that creates cannot hold a WHERE inside an element",
            ));
        }
        let start = self.node_pattern(&part.element.start, scope, usage, introduced)?;
        let mut steps = Vec::new();
        for step in &part.element.steps {
            let relationship =
                self.relationship_pattern(&step.relationship, scope, usage, introduced)?;
            let node = self.node_pattern(&step.node, scope, usage, introduced)?;
            steps.push(Step { relationship, node });
        }
        if matches!(usage, PatternUse::Create | PatternUse::Merge)
            && steps.is_empty()
            && start.bound
        {
            return Err(error(
                ErrorKind::VariableAlreadyBound,
                "a bound node cannot be created again",
            ));
        }
        let path = match &part.path_variable {
            Some(name) => {
                if scope.get(&name.0).is_some() {
                    return Err(error(
                        ErrorKind::VariableAlreadyBound,
                        format!("path `{}` also names an element of its pattern", name.0),
                    ));
                }
                let slot = self.slot();
                scope.insert(&name.0, slot, Kind::Path);
                introduced.push(slot);
                Some(slot)
            }
            None => None,
        };
        Ok(PatternPart {
            path,
            selector: part.selector,
            start,
            steps,
            left: 0,
            seeks: Vec::new(),
            others: Vec::new(),
        })
    }

    fn pattern_properties(
        &mut self,
        properties: Option<&ast::Properties>,
        scope: &Scope,
        usage: PatternUse,
    ) -> Result<Option<Expr>, Error> {
        match properties {
            None => Ok(None),
            Some(ast::Properties::Map(entries)) => {
                let mut bound = Vec::new();
                for (key, value) in entries {
                    bound.push((key.0.clone(), self.expr(value, scope, &mut Mode::Plain)?));
                }
                Ok(Some(Expr::Map(bound)))
            }
            Some(ast::Properties::Parameter(name)) => {
                if usage != PatternUse::Create {
                    return Err(error(
                        ErrorKind::InvalidParameterUse,
                        "a parameter map is only allowed in a pattern that creates",
                    ));
                }
                Ok(Some(Expr::Parameter(self.parameter(&name.0)?)))
            }
        }
    }

    fn node_pattern(
        &mut self,
        node: &ast::NodePattern,
        scope: &mut Scope,
        usage: PatternUse,
        introduced: &mut Vec<Slot>,
    ) -> Result<NodePattern, Error> {
        let properties = self.pattern_properties(node.properties.as_ref(), scope, usage)?;
        let labels = self.pattern_labels(node.labels.as_ref(), scope, usage, introduced)?;
        if matches!(usage, PatternUse::Create | PatternUse::Merge)
            && labels
                .as_ref()
                .is_some_and(|labels| labels.label_set().is_none())
        {
            return Err(error(
                ErrorKind::NoLabelSet,
                "a node to create takes labels joined by `&` or `:` only",
            ));
        }
        let (slot, bound) = match &node.variable {
            Some(name) => match scope.get(&name.0) {
                Some(variable) => {
                    if !matches!(variable.kind, Kind::Node | Kind::Unknown) {
                        return Err(error(
                            ErrorKind::VariableTypeConflict,
                            format!("variable `{}` is not a node", name.0),
                        ));
                    }
                    if matches!(usage, PatternUse::Create | PatternUse::Merge)
                        && (labels.is_some() || properties.is_some())
                    {
                        return Err(error(
                            ErrorKind::VariableAlreadyBound,
                            format!("node `{}` is already bound", name.0),
                        ));
                    }
                    (variable.slot, true)
                }
                None => {
                    let slot = self.slot();
                    scope.insert(&name.0, slot, Kind::Node);
                    introduced.push(slot);
                    (slot, false)
                }
            },
            None => {
                let slot = self.slot();
                introduced.push(slot);
                (slot, false)
            }
        };
        Ok(NodePattern {
            slot,
            bound,
            labels,
            properties,
        })
    }

    fn relationship_pattern(
        &mut self,
        relationship: &ast::RelationshipPattern,
        scope: &mut Scope,
        usage: PatternUse,
        introduced: &mut Vec<Slot>,
    ) -> Result<RelationshipPattern, Error> {
        let creates = matches!(usage, PatternUse::Create | PatternUse::Merge);
        if creates {
            if let Some(name) = &relationship.variable
                && scope.get(&name.0).is_some()
            {
                return Err(error(
                    ErrorKind::VariableAlreadyBound,
                    format!("relationship `{}` is already bound", name.0),
                ));
            }
            if relationship.length.is_some() {
                return Err(error(
                    ErrorKind::CreatingVarLength,
                    "a variable-length relationship cannot be created",
                ));
            }
            if !matches!(
                relationship.labels,
                Some(ast::LabelExpr::Name(_) | ast::LabelExpr::Dynamic(_, LabelQuantifier::All))
            ) {
                return Err(error(
                    ErrorKind::NoSingleRelationshipType,
                    "a relationship to create needs exactly one type",
                ));
            }
            let undirected = matches!(
                relationship.direction,
                Direction::Undirected
                    | Direction::IncomingOrUndirected
                    | Direction::UndirectedOrOutgoing
            );
            let either_way = matches!(
                relationship.direction,
                Direction::Any | Direction::IncomingOrOutgoing
            );
            if undirected || (usage == PatternUse::Create && either_way) {
                return Err(error(
                    ErrorKind::RequiresDirectedRelationship,
                    "a relationship to create needs a direction, since every stored edge has one",
                ));
            }
        }
        let properties = self.pattern_properties(relationship.properties.as_ref(), scope, usage)?;
        let labels = self.pattern_labels(relationship.labels.as_ref(), scope, usage, introduced)?;
        let length = relationship.length.map(|length| Hops {
            min: length.min.unwrap_or(1),
            max: length.max,
        });
        let kind = if length.is_some() {
            Kind::RelationshipList
        } else {
            Kind::Relationship
        };
        let (slot, bound) = match &relationship.variable {
            Some(name) => match scope.get(&name.0) {
                Some(variable) => {
                    let list_of_relationships = kind == Kind::RelationshipList
                        && matches!(variable.kind, Kind::Value | Kind::List);
                    if variable.kind != kind
                        && variable.kind != Kind::Unknown
                        && !list_of_relationships
                    {
                        return Err(error(
                            ErrorKind::VariableTypeConflict,
                            format!("variable `{}` is not a relationship", name.0),
                        ));
                    }
                    if introduced.contains(&variable.slot) {
                        return Err(error(
                            ErrorKind::RelationshipUniquenessViolation,
                            format!("relationship `{}` appears twice in one pattern", name.0),
                        ));
                    }
                    (variable.slot, true)
                }
                None => {
                    let slot = self.slot();
                    scope.insert(&name.0, slot, kind);
                    introduced.push(slot);
                    (slot, false)
                }
            },
            None => {
                let slot = self.slot();
                introduced.push(slot);
                (slot, false)
            }
        };
        Ok(RelationshipPattern {
            slot,
            bound,
            anonymous: relationship.variable.is_none(),
            labels,
            direction: relationship.direction,
            length,
            properties,
        })
    }

    fn pattern_labels(
        &mut self,
        labels: Option<&ast::LabelExpr>,
        scope: &Scope,
        usage: PatternUse,
        introduced: &[Slot],
    ) -> Result<Option<Labels>, Error> {
        let Some(labels) = labels else {
            return Ok(None);
        };
        let bound = self.labels(labels, scope, &mut Mode::Plain)?;
        if usage != PatternUse::Create
            && bound
                .exprs()
                .into_iter()
                .any(|label| !seek::independent(label, introduced))
        {
            return Err(error(
                ErrorKind::UndefinedVariable,
                "a dynamic label or type reads a variable that its own pattern binds",
            ));
        }
        Ok(Some(bound))
    }

    pub(super) fn filter(
        &mut self,
        filter: &ast::Expr,
        scope: &Scope,
        mode: &mut Mode<'_>,
    ) -> Result<Expr, Error> {
        let bound = self.expr(filter, scope, mode)?;
        self.expect_shape(filter, scope, &[Shape::Boolean]);
        Ok(bound)
    }
}
