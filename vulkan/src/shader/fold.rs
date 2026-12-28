//! Branches that a pipeline's constants rule out, dropped: what they would write is then not
//! written as far as the driver knows, and there is less to compile.

use naga::{
    BinaryOperator as B, Block, Expression as E, Function, Handle, Literal as L, Module,
    Statement as S, UnaryOperator as U,
};

pub fn dead_branches(m: &mut Module) {
    let handles: Vec<_> = m.functions.iter().map(|(h, _)| h).collect();
    for h in handles {
        let mut f = std::mem::take(&mut m.functions[h]);
        let body = std::mem::take(&mut f.body);
        f.body = block(m, &f, body);
        m.functions[h] = f;
    }
}

fn block(m: &Module, f: &Function, b: Block) -> Block {
    let mut out = Block::with_capacity(b.len());
    for (s, at) in b.span_into_iter() {
        let s = match s {
            S::If {
                condition,
                accept,
                reject,
            } => match value(m, f, condition) {
                Some(L::Bool(yes)) => S::Block(block(m, f, if yes { accept } else { reject })),
                _ => S::If {
                    condition,
                    accept: block(m, f, accept),
                    reject: block(m, f, reject),
                },
            },
            S::Block(b) => S::Block(block(m, f, b)),
            S::Loop {
                body,
                continuing,
                break_if,
            } => S::Loop {
                body: block(m, f, body),
                continuing: block(m, f, continuing),
                break_if,
            },
            S::Switch {
                selector,
                mut cases,
            } => {
                for c in &mut cases {
                    c.body = block(m, f, std::mem::take(&mut c.body));
                }
                S::Switch { selector, cases }
            },
            s => s,
        };
        out.push(s, at);
    }
    out
}

fn value(m: &Module, f: &Function, h: Handle<E>) -> Option<L> {
    match f.expressions[h] {
        E::Literal(l) => Some(l),
        E::Constant(c) => match m.global_expressions[m.constants[c].init] {
            E::Literal(l) => Some(l),
            _ => None,
        },
        E::Unary {
            op: U::LogicalNot,
            expr,
        } => match value(m, f, expr)? {
            L::Bool(b) => Some(L::Bool(!b)),
            _ => None,
        },
        E::Binary { op, left, right } => {
            let (a, b) = (value(m, f, left), value(m, f, right));
            let known = |x: &Option<L>, v| matches!(x, Some(L::Bool(b)) if *b == v);
            match op {
                B::LogicalAnd | B::And if known(&a, false) || known(&b, false) => {
                    return Some(L::Bool(false))
                },
                B::LogicalOr | B::InclusiveOr if known(&a, true) || known(&b, true) => {
                    return Some(L::Bool(true))
                },
                _ => {},
            }
            let (a, b) = match (a?, b?) {
                (L::Bool(a), L::Bool(b)) => (a as i64, b as i64),
                (L::I32(a), L::I32(b)) => (a as i64, b as i64),
                (L::U32(a), L::U32(b)) => (a as i64, b as i64),
                _ => return None,
            };
            Some(L::Bool(match op {
                B::Equal => a == b,
                B::NotEqual => a != b,
                B::Less => a < b,
                B::LessEqual => a <= b,
                B::Greater => a > b,
                B::GreaterEqual => a >= b,
                B::LogicalAnd => a != 0 && b != 0,
                B::LogicalOr => a != 0 || b != 0,
                _ => return None,
            }))
        },
        _ => None,
    }
}
