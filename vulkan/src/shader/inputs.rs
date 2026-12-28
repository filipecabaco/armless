//! What an invocation is told (its workgroup, its place in it), given to the shader as arguments.
//!
//! naga copies each into a private variable, which WGSL takes to differ between the invocations of
//! a workgroup, whatever it holds: a barrier in a loop over a workgroup's id is then refused.

use naga::{Expression, LocalVariable, Module, Statement};

pub fn as_arguments(m: &mut Module) {
    for e in 0..m.entry_points.len() {
        let entry = &m.entry_points[e].function;
        // The copies, and the function that is called after them
        let mut copies = vec![];
        let mut callee = None;
        for s in entry.body.iter() {
            match s {
                Statement::Store { pointer, value } => {
                    if let (Expression::GlobalVariable(g), Expression::FunctionArgument(_)) =
                        (&entry.expressions[*pointer], &entry.expressions[*value])
                    {
                        copies.push((*g, *value));
                    }
                },
                Statement::Call { function, .. } if callee.is_none() => callee = Some(*function),
                Statement::Call { .. } => return,
                _ => {},
            }
        }
        let Some(callee) = callee else { continue };
        let mut given = vec![];
        for (g, value) in copies {
            let ty = m.global_variables[g].ty;
            let f = &mut m.functions[callee];
            let used: Vec<_> = f
                .expressions
                .iter()
                .filter(|(_, x)| matches!(x, Expression::GlobalVariable(h) if *h == g))
                .map(|(h, _)| h)
                .collect();
            if used.is_empty() {
                continue;
            }
            let index = f.arguments.len() as u32;
            f.arguments.push(naga::FunctionArgument {
                name: None,
                ty,
                binding: None,
            });
            let local = f.local_variables.append(
                LocalVariable {
                    name: None,
                    ty,
                    init: None,
                },
                Default::default(),
            );
            for h in used {
                f.expressions[h] = Expression::LocalVariable(local);
            }
            let pointer = f
                .expressions
                .append(Expression::LocalVariable(local), Default::default());
            let argument = f
                .expressions
                .append(Expression::FunctionArgument(index), Default::default());
            let mut body = naga::Block::new();
            body.push(
                Statement::Store {
                    pointer,
                    value: argument,
                },
                Default::default(),
            );
            let rest = std::mem::take(&mut f.body);
            body.extend_block(rest);
            f.body = body;
            given.push(value);
        }
        for s in m.entry_points[e].function.body.iter_mut() {
            if let Statement::Call { arguments, .. } = s {
                arguments.extend(given.iter().copied());
            }
        }
    }
}
