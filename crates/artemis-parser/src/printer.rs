//! GraphQL AST printer supporting pretty and compact round-trip formatting.

use std::fmt;

use crate::ast::{
    Argument, Definition, Directive, DirectiveDefinition, DirectiveExtension, Document,
    EnumTypeDefinition, EnumTypeExtension, EnumValueDefinition, Field, FieldDefinition,
    FragmentDefinition, FragmentSpread, InlineFragment, InputObjectTypeDefinition,
    InputObjectTypeExtension, InputValueDefinition, InterfaceTypeDefinition,
    InterfaceTypeExtension, Name, ObjectTypeDefinition, ObjectTypeExtension, OperationDefinition,
    OperationType, RootOperationTypeDefinition, ScalarTypeDefinition, ScalarTypeExtension,
    SchemaCoordinate, SchemaDefinition, SchemaExtension, Selection, SelectionSet, StringValue,
    Type, TypeDefinition, TypeExtension, UnionTypeDefinition, UnionTypeExtension, Value, ValueKind,
    VariableDefinition,
};

/// Options controlling how GraphQL AST nodes are formatted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrintOptions {
    /// Indentation unit per nesting level in pretty mode (default `"  "`).
    pub indent: &'static str,
    /// If `true`, omit unnecessary whitespace and newlines (single-line output).
    pub compact: bool,
}

impl Default for PrintOptions {
    fn default() -> Self {
        Self {
            indent: "  ",
            compact: false,
        }
    }
}

/// Format a [`Document`] into canonical pretty-printed GraphQL source text.
pub fn print_document(doc: &Document) -> String {
    print_document_with_options(doc, PrintOptions::default())
}

/// Format a [`Document`] into compact GraphQL source text with minimal whitespace.
pub fn print_document_compact(doc: &Document) -> String {
    print_document_with_options(
        doc,
        PrintOptions {
            indent: "",
            compact: true,
        },
    )
}

/// Format a [`Document`] using explicit [`PrintOptions`].
pub fn print_document_with_options(doc: &Document, options: PrintOptions) -> String {
    let mut out = String::with_capacity(256);
    let mut printer = Printer::new(&mut out, options);
    printer.print_document(doc);
    out
}

/// Format a single [`Value`] into GraphQL syntax.
pub fn print_value(value: &Value) -> String {
    let mut out = String::new();
    let mut printer = Printer::new(&mut out, PrintOptions::default());
    printer.print_value(value);
    out
}

/// Format a single [`Type`] into GraphQL syntax.
pub fn print_type(ty: &Type) -> String {
    let mut out = String::new();
    let mut printer = Printer::new(&mut out, PrintOptions::default());
    printer.print_type(ty);
    out
}

/// Format a [`SchemaCoordinate`] into GraphQL syntax.
pub fn print_schema_coordinate(coord: &SchemaCoordinate) -> String {
    coord.to_string()
}

/// Format a Rust string slice as a single-line GraphQL string literal (`"..."`),
/// escaping quotes, backslashes, and ASCII/C1 control characters (`U+0000..=U+001F`,
/// `U+007F..=U+009F`).
pub fn print_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    let mut printer = Printer::new(&mut out, PrintOptions::default());
    printer.write_quoted_string(s);
    out
}

/// Return `true` if `s` can be faithfully printed as a GraphQL block string
/// (`"""..."""`) and decoded back identically by `BlockStringValue`.
pub fn is_printable_as_block_string(s: &str) -> bool {
    if s.is_empty() {
        return true;
    }

    for b in s.bytes() {
        if b < 0x20 && !matches!(b, b'\t' | b'\n') {
            return false;
        }
    }

    if !s.contains('\n') {
        return !s.bytes().all(|b| b == b' ' || b == b'\t');
    }

    let mut lines = s.split('\n');
    let first = lines.next().unwrap_or("");
    if first.bytes().all(|b| b == b' ' || b == b'\t') {
        return false;
    }

    let mut has_zero_indent_after_first = false;
    let mut last = first;
    for line in lines {
        last = line;
        if !line.bytes().all(|b| b == b' ' || b == b'\t')
            && !line.starts_with(' ')
            && !line.starts_with('\t')
        {
            has_zero_indent_after_first = true;
        }
    }

    if last.bytes().all(|b| b == b' ' || b == b'\t') {
        return false;
    }

    let first_zero_indent = !first.starts_with(' ') && !first.starts_with('\t');
    first_zero_indent || has_zero_indent_after_first
}

struct Printer<'a, W: fmt::Write> {
    out: &'a mut W,
    options: PrintOptions,
    indent_level: usize,
}

impl<'a, W: fmt::Write> Printer<'a, W> {
    fn new(out: &'a mut W, options: PrintOptions) -> Self {
        Self {
            out,
            options,
            indent_level: 0,
        }
    }

    #[inline]
    fn write_str(&mut self, s: &str) {
        let _ = self.out.write_str(s);
    }

    #[inline]
    fn write_char(&mut self, c: char) {
        let _ = self.out.write_char(c);
    }

    fn write_indent(&mut self) {
        if !self.options.compact {
            for _ in 0..self.indent_level {
                self.write_str(self.options.indent);
            }
        }
    }

    fn write_newline(&mut self) {
        if self.options.compact {
            self.write_char(' ');
        } else {
            self.write_char('\n');
        }
    }

    fn print_document(&mut self, doc: &Document) {
        for (i, def) in doc.definitions.iter().enumerate() {
            if i > 0 {
                if self.options.compact {
                    self.write_char(' ');
                } else {
                    self.write_str("\n\n");
                }
            }
            self.print_definition(def);
        }
        if !self.options.compact && !doc.definitions.is_empty() {
            self.write_char('\n');
        }
    }

    fn print_definition(&mut self, def: &Definition) {
        match def {
            Definition::Operation(op) => self.print_operation(op),
            Definition::Fragment(frag) => self.print_fragment_definition(frag),
            Definition::Schema(schema) => self.print_schema_definition(schema),
            Definition::Type(ty) => self.print_type_definition(ty),
            Definition::Directive(dir) => self.print_directive_definition(dir),
            Definition::SchemaExtension(ext) => self.print_schema_extension(ext),
            Definition::TypeExtension(ext) => self.print_type_extension(ext),
            Definition::DirectiveExtension(ext) => self.print_directive_extension(ext),
        }
    }

    // -------------------------------------------------------------------------
    // Executable Definitions
    // -------------------------------------------------------------------------

    fn print_operation(&mut self, op: &OperationDefinition) {
        let is_shorthand = op.shorthand
            && op.description.is_none()
            && op.operation_type == OperationType::Query
            && op.name.is_none()
            && op.variable_definitions.is_empty()
            && op.directives.is_empty();

        if !is_shorthand {
            self.print_description(op.description.as_ref());
            self.write_str(op.operation_type.as_str());
            if let Some(name) = &op.name {
                self.write_char(' ');
                self.write_str(&name.value);
            }
            self.print_variable_definitions(&op.variable_definitions);
            self.print_directives(&op.directives);
            self.write_char(' ');
        }
        self.print_selection_set(&op.selection_set);
    }

    fn print_variable_definitions(&mut self, vars: &[VariableDefinition]) {
        if vars.is_empty() {
            return;
        }
        let multiline = !self.options.compact && vars.iter().any(|v| v.description.is_some());
        self.write_char('(');
        if multiline {
            self.indent_level += 1;
            for var in vars {
                self.write_char('\n');
                self.write_indent();
                self.print_variable_definition(var);
            }
            self.indent_level -= 1;
            self.write_char('\n');
            self.write_indent();
        } else {
            for (i, var) in vars.iter().enumerate() {
                if i > 0 {
                    self.write_str(if self.options.compact { "," } else { ", " });
                }
                self.print_variable_definition(var);
            }
        }
        self.write_char(')');
    }

    fn print_variable_definition(&mut self, var: &VariableDefinition) {
        self.print_description(var.description.as_ref());
        self.write_char('$');
        self.write_str(&var.variable.value);
        self.write_str(if self.options.compact { ":" } else { ": " });
        self.print_type(&var.ty);
        if let Some(default) = &var.default_value {
            self.write_str(if self.options.compact { "=" } else { " = " });
            self.print_value(default);
        }
        self.print_directives(&var.directives);
    }

    fn print_selection_set(&mut self, set: &SelectionSet) {
        self.write_char('{');
        if set.selections.is_empty() {
            self.write_char('}');
            return;
        }
        self.indent_level += 1;
        for (i, sel) in set.selections.iter().enumerate() {
            if self.options.compact {
                if i > 0 {
                    self.write_char(' ');
                }
            } else {
                self.write_char('\n');
                self.write_indent();
            }
            self.print_selection(sel);
        }
        self.indent_level -= 1;
        if !self.options.compact {
            self.write_char('\n');
            self.write_indent();
        }
        self.write_char('}');
    }

    fn print_selection(&mut self, sel: &Selection) {
        match sel {
            Selection::Field(f) => self.print_field(f),
            Selection::FragmentSpread(s) => self.print_fragment_spread(s),
            Selection::InlineFragment(i) => self.print_inline_fragment(i),
        }
    }

    fn print_field(&mut self, field: &Field) {
        if let Some(alias) = &field.alias {
            self.write_str(&alias.value);
            self.write_str(if self.options.compact { ":" } else { ": " });
        }
        self.write_str(&field.name.value);
        self.print_arguments(&field.arguments);
        self.print_directives(&field.directives);
        if let Some(ss) = &field.selection_set {
            if !self.options.compact {
                self.write_char(' ');
            }
            self.print_selection_set(ss);
        }
    }

    fn print_arguments(&mut self, args: &[Argument]) {
        if args.is_empty() {
            return;
        }
        self.write_char('(');
        for (i, arg) in args.iter().enumerate() {
            if i > 0 {
                self.write_str(if self.options.compact { "," } else { ", " });
            }
            self.write_str(&arg.name.value);
            self.write_str(if self.options.compact { ":" } else { ": " });
            self.print_value(&arg.value);
        }
        self.write_char(')');
    }

    fn print_fragment_spread(&mut self, spread: &FragmentSpread) {
        self.write_str("...");
        self.write_str(&spread.fragment_name.value);
        self.print_directives(&spread.directives);
    }

    fn print_inline_fragment(&mut self, frag: &InlineFragment) {
        self.write_str("...");
        if let Some(tc) = &frag.type_condition {
            self.write_str(" on ");
            self.write_str(&tc.value);
        }
        self.print_directives(&frag.directives);
        if !self.options.compact || frag.type_condition.is_some() || !frag.directives.is_empty() {
            self.write_char(' ');
        }
        self.print_selection_set(&frag.selection_set);
    }

    fn print_fragment_definition(&mut self, frag: &FragmentDefinition) {
        self.print_description(frag.description.as_ref());
        self.write_str("fragment ");
        self.write_str(&frag.name.value);
        self.write_str(" on ");
        self.write_str(&frag.type_condition.value);
        self.print_directives(&frag.directives);
        self.write_char(' ');
        self.print_selection_set(&frag.selection_set);
    }

    // -------------------------------------------------------------------------
    // Values, Types & Directives
    // -------------------------------------------------------------------------

    fn print_value(&mut self, value: &Value) {
        match &value.kind {
            ValueKind::Variable(name) => {
                self.write_char('$');
                self.write_str(&name.value);
            }
            ValueKind::Int(raw) | ValueKind::Float(raw) => self.write_str(raw),
            ValueKind::String(sv) => self.print_string_value(sv),
            ValueKind::Boolean(b) => self.write_str(if *b { "true" } else { "false" }),
            ValueKind::Null => self.write_str("null"),
            ValueKind::Enum(name) => self.write_str(&name.value),
            ValueKind::List(items) => {
                self.write_char('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        self.write_str(if self.options.compact { "," } else { ", " });
                    }
                    self.print_value(item);
                }
                self.write_char(']');
            }
            ValueKind::Object(fields) => {
                self.write_char('{');
                for (i, field) in fields.iter().enumerate() {
                    if i > 0 {
                        self.write_str(if self.options.compact { "," } else { ", " });
                    } else if !self.options.compact {
                        self.write_char(' ');
                    }
                    self.write_str(&field.name.value);
                    self.write_str(if self.options.compact { ":" } else { ": " });
                    self.print_value(&field.value);
                }
                if !fields.is_empty() && !self.options.compact {
                    self.write_char(' ');
                }
                self.write_char('}');
            }
        }
    }

    fn print_type(&mut self, ty: &Type) {
        match ty {
            Type::Named(name) => self.write_str(&name.value),
            Type::List { inner, .. } => {
                self.write_char('[');
                self.print_type(inner);
                self.write_char(']');
            }
            Type::NonNull { inner, .. } => {
                self.print_type(inner);
                self.write_char('!');
            }
        }
    }

    fn print_directives(&mut self, directives: &[Directive]) {
        for dir in directives {
            self.write_str(" @");
            self.write_str(&dir.name.value);
            self.print_arguments(&dir.arguments);
        }
    }

    fn print_description(&mut self, desc: Option<&StringValue>) {
        let Some(sv) = desc else {
            return;
        };
        self.print_string_value(sv);
        self.write_newline();
        if !self.options.compact {
            self.write_indent();
        }
    }

    fn print_string_value(&mut self, sv: &StringValue) {
        if sv.block && !self.options.compact && is_printable_as_block_string(&sv.value) {
            self.write_block_string(&sv.value);
        } else {
            self.write_quoted_string(&sv.value);
        }
    }

    fn write_quoted_string(&mut self, s: &str) {
        self.write_char('"');
        for ch in s.chars() {
            match ch {
                '"' => self.write_str("\\\""),
                '\\' => self.write_str("\\\\"),
                '\u{0008}' => self.write_str("\\b"),
                '\u{000C}' => self.write_str("\\f"),
                '\n' => self.write_str("\\n"),
                '\r' => self.write_str("\\r"),
                '\t' => self.write_str("\\t"),
                c if (c as u32) < 0x20 || (0x7F..=0x9F).contains(&(c as u32)) => {
                    let _ = write!(self.out, "\\u{:04X}", c as u32);
                }
                c => self.write_char(c),
            }
        }
        self.write_char('"');
    }

    fn write_block_string(&mut self, s: &str) {
        if s.is_empty() {
            self.write_str("\"\"\"\"\"\"");
            return;
        }

        let escaped = if s.contains("\"\"\"") {
            std::borrow::Cow::Owned(s.replace("\"\"\"", "\\\"\"\""))
        } else {
            std::borrow::Cow::Borrowed(s)
        };

        let is_single_line = !escaped.contains('\n');
        let has_leading_space = escaped.starts_with(' ') || escaped.starts_with('\t');
        let has_trailing_quote_or_slash = escaped.ends_with('"') || escaped.ends_with('\\');

        if is_single_line && has_leading_space {
            // Keep on the opening line so `BlockStringValue` does not strip leading whitespace.
            self.write_str("\"\"\"");
            self.write_str(&escaped);
            if has_trailing_quote_or_slash {
                self.write_char('\n');
                self.write_indent();
            }
            self.write_str("\"\"\"");
            return;
        }

        self.write_str("\"\"\"\n");
        for line in escaped.split('\n') {
            if !line.is_empty() {
                self.write_indent();
                self.write_str(line);
            }
            self.write_char('\n');
        }
        self.write_indent();
        self.write_str("\"\"\"");
    }

    // -------------------------------------------------------------------------
    // Type System Definitions
    // -------------------------------------------------------------------------

    fn print_schema_definition(&mut self, schema: &SchemaDefinition) {
        self.print_description(schema.description.as_ref());
        self.write_str("schema");
        self.print_directives(&schema.directives);
        self.write_char(' ');
        self.print_root_operation_types(&schema.root_operation_types);
    }

    fn print_root_operation_types(&mut self, ops: &[RootOperationTypeDefinition]) {
        self.write_char('{');
        if ops.is_empty() {
            self.write_char('}');
            return;
        }
        self.indent_level += 1;
        for (i, op) in ops.iter().enumerate() {
            if self.options.compact {
                if i > 0 {
                    self.write_char(' ');
                }
            } else {
                self.write_char('\n');
                self.write_indent();
            }
            self.write_str(op.operation_type.as_str());
            self.write_str(if self.options.compact { ":" } else { ": " });
            self.write_str(&op.named_type.value);
        }
        self.indent_level -= 1;
        if !self.options.compact {
            self.write_char('\n');
            self.write_indent();
        }
        self.write_char('}');
    }

    fn print_type_definition(&mut self, def: &TypeDefinition) {
        match def {
            TypeDefinition::Scalar(s) => self.print_scalar_definition(s),
            TypeDefinition::Object(o) => self.print_object_definition(o),
            TypeDefinition::Interface(i) => self.print_interface_definition(i),
            TypeDefinition::Union(u) => self.print_union_definition(u),
            TypeDefinition::Enum(e) => self.print_enum_definition(e),
            TypeDefinition::InputObject(i) => self.print_input_object_definition(i),
        }
    }

    fn print_scalar_definition(&mut self, scalar: &ScalarTypeDefinition) {
        self.print_description(scalar.description.as_ref());
        self.write_str("scalar ");
        self.write_str(&scalar.name.value);
        self.print_directives(&scalar.directives);
    }

    fn print_object_definition(&mut self, obj: &ObjectTypeDefinition) {
        self.print_description(obj.description.as_ref());
        self.write_str("type ");
        self.write_str(&obj.name.value);
        self.print_implements(&obj.implements);
        self.print_directives(&obj.directives);
        self.print_fields_definition(&obj.fields);
    }

    fn print_interface_definition(&mut self, iface: &InterfaceTypeDefinition) {
        self.print_description(iface.description.as_ref());
        self.write_str("interface ");
        self.write_str(&iface.name.value);
        self.print_implements(&iface.implements);
        self.print_directives(&iface.directives);
        self.print_fields_definition(&iface.fields);
    }

    fn print_implements(&mut self, implements: &[Name]) {
        if implements.is_empty() {
            return;
        }
        self.write_str(" implements ");
        for (i, name) in implements.iter().enumerate() {
            if i > 0 {
                self.write_str(" & ");
            }
            self.write_str(&name.value);
        }
    }

    fn print_fields_definition(&mut self, fields: &[FieldDefinition]) {
        if fields.is_empty() {
            return;
        }
        self.write_str(" {");
        self.indent_level += 1;
        for (i, field) in fields.iter().enumerate() {
            if self.options.compact {
                if i > 0 {
                    self.write_char(' ');
                }
            } else {
                self.write_char('\n');
                self.write_indent();
            }
            self.print_field_definition(field);
        }
        self.indent_level -= 1;
        if !self.options.compact {
            self.write_char('\n');
            self.write_indent();
        }
        self.write_char('}');
    }

    fn print_field_definition(&mut self, field: &FieldDefinition) {
        self.print_description(field.description.as_ref());
        self.write_str(&field.name.value);
        self.print_arguments_definition(&field.arguments);
        self.write_str(if self.options.compact { ":" } else { ": " });
        self.print_type(&field.ty);
        self.print_directives(&field.directives);
    }

    fn print_arguments_definition(&mut self, args: &[InputValueDefinition]) {
        if args.is_empty() {
            return;
        }

        let multiline = !self.options.compact && args.iter().any(|a| a.description.is_some());

        self.write_char('(');
        if multiline {
            self.indent_level += 1;
            for arg in args {
                self.write_char('\n');
                self.write_indent();
                self.print_input_value_definition(arg);
            }
            self.indent_level -= 1;
            self.write_char('\n');
            self.write_indent();
        } else {
            for (i, arg) in args.iter().enumerate() {
                if i > 0 {
                    self.write_str(if self.options.compact { "," } else { ", " });
                }
                self.print_input_value_definition(arg);
            }
        }
        self.write_char(')');
    }

    fn print_input_value_definition(&mut self, arg: &InputValueDefinition) {
        self.print_description(arg.description.as_ref());
        self.write_str(&arg.name.value);
        self.write_str(if self.options.compact { ":" } else { ": " });
        self.print_type(&arg.ty);
        if let Some(default) = &arg.default_value {
            self.write_str(if self.options.compact { "=" } else { " = " });
            self.print_value(default);
        }
        self.print_directives(&arg.directives);
    }

    fn print_union_definition(&mut self, union_def: &UnionTypeDefinition) {
        self.print_description(union_def.description.as_ref());
        self.write_str("union ");
        self.write_str(&union_def.name.value);
        self.print_directives(&union_def.directives);
        self.print_union_members(&union_def.member_types);
    }

    fn print_union_members(&mut self, members: &[Name]) {
        if members.is_empty() {
            return;
        }
        self.write_str(" = ");
        for (i, member) in members.iter().enumerate() {
            if i > 0 {
                self.write_str(" | ");
            }
            self.write_str(&member.value);
        }
    }

    fn print_enum_definition(&mut self, enum_def: &EnumTypeDefinition) {
        self.print_description(enum_def.description.as_ref());
        self.write_str("enum ");
        self.write_str(&enum_def.name.value);
        self.print_directives(&enum_def.directives);
        self.print_enum_values(&enum_def.values);
    }

    fn print_enum_values(&mut self, values: &[EnumValueDefinition]) {
        if values.is_empty() {
            return;
        }
        self.write_str(" {");
        self.indent_level += 1;
        for (i, val) in values.iter().enumerate() {
            if self.options.compact {
                if i > 0 {
                    self.write_char(' ');
                }
            } else {
                self.write_char('\n');
                self.write_indent();
            }
            self.print_description(val.description.as_ref());
            self.write_str(&val.name.value);
            self.print_directives(&val.directives);
        }
        self.indent_level -= 1;
        if !self.options.compact {
            self.write_char('\n');
            self.write_indent();
        }
        self.write_char('}');
    }

    fn print_input_object_definition(&mut self, input: &InputObjectTypeDefinition) {
        self.print_description(input.description.as_ref());
        self.write_str("input ");
        self.write_str(&input.name.value);
        self.print_directives(&input.directives);
        self.print_input_fields(&input.fields);
    }

    fn print_input_fields(&mut self, fields: &[InputValueDefinition]) {
        if fields.is_empty() {
            return;
        }
        self.write_str(" {");
        self.indent_level += 1;
        for (i, field) in fields.iter().enumerate() {
            if self.options.compact {
                if i > 0 {
                    self.write_char(' ');
                }
            } else {
                self.write_char('\n');
                self.write_indent();
            }
            self.print_input_value_definition(field);
        }
        self.indent_level -= 1;
        if !self.options.compact {
            self.write_char('\n');
            self.write_indent();
        }
        self.write_char('}');
    }

    fn print_directive_definition(&mut self, dir: &DirectiveDefinition) {
        self.print_description(dir.description.as_ref());
        self.write_str("directive @");
        self.write_str(&dir.name.value);
        self.print_arguments_definition(&dir.arguments);
        self.print_directives(&dir.directives);
        if dir.repeatable {
            self.write_str(" repeatable");
        }
        self.write_str(" on ");
        for (i, loc) in dir.locations.iter().enumerate() {
            if i > 0 {
                self.write_str(" | ");
            }
            self.write_str(loc.kind.as_str());
        }
    }

    fn print_directive_extension(&mut self, ext: &DirectiveExtension) {
        self.write_str("extend directive @");
        self.write_str(&ext.name.value);
        self.print_directives(&ext.directives);
    }

    // -------------------------------------------------------------------------
    // Type System Extensions
    // -------------------------------------------------------------------------

    fn print_schema_extension(&mut self, ext: &SchemaExtension) {
        self.write_str("extend schema");
        self.print_directives(&ext.directives);
        if !ext.root_operation_types.is_empty() {
            self.write_char(' ');
            self.print_root_operation_types(&ext.root_operation_types);
        }
    }

    fn print_type_extension(&mut self, ext: &TypeExtension) {
        match ext {
            TypeExtension::Scalar(s) => self.print_scalar_extension(s),
            TypeExtension::Object(o) => self.print_object_extension(o),
            TypeExtension::Interface(i) => self.print_interface_extension(i),
            TypeExtension::Union(u) => self.print_union_extension(u),
            TypeExtension::Enum(e) => self.print_enum_extension(e),
            TypeExtension::InputObject(i) => self.print_input_object_extension(i),
        }
    }

    fn print_scalar_extension(&mut self, ext: &ScalarTypeExtension) {
        self.write_str("extend scalar ");
        self.write_str(&ext.name.value);
        self.print_directives(&ext.directives);
    }

    fn print_object_extension(&mut self, ext: &ObjectTypeExtension) {
        self.write_str("extend type ");
        self.write_str(&ext.name.value);
        self.print_implements(&ext.implements);
        self.print_directives(&ext.directives);
        self.print_fields_definition(&ext.fields);
    }

    fn print_interface_extension(&mut self, ext: &InterfaceTypeExtension) {
        self.write_str("extend interface ");
        self.write_str(&ext.name.value);
        self.print_implements(&ext.implements);
        self.print_directives(&ext.directives);
        self.print_fields_definition(&ext.fields);
    }

    fn print_union_extension(&mut self, ext: &UnionTypeExtension) {
        self.write_str("extend union ");
        self.write_str(&ext.name.value);
        self.print_directives(&ext.directives);
        self.print_union_members(&ext.member_types);
    }

    fn print_enum_extension(&mut self, ext: &EnumTypeExtension) {
        self.write_str("extend enum ");
        self.write_str(&ext.name.value);
        self.print_directives(&ext.directives);
        self.print_enum_values(&ext.values);
    }

    fn print_input_object_extension(&mut self, ext: &InputObjectTypeExtension) {
        self.write_str("extend input ");
        self.write_str(&ext.name.value);
        self.print_directives(&ext.directives);
        self.print_input_fields(&ext.fields);
    }
}

impl fmt::Display for SchemaCoordinate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Type { name, .. } => f.write_str(&name.value),
            Self::Member {
                name, member_name, ..
            } => write!(f, "{}.{}", name.value, member_name.value),
            Self::Argument {
                name,
                field_name,
                argument_name,
                ..
            } => write!(
                f,
                "{}.{}({}:)",
                name.value, field_name.value, argument_name.value
            ),
            Self::Directive { name, .. } => write!(f, "@{}", name.value),
            Self::DirectiveArgument {
                name,
                argument_name,
                ..
            } => write!(f, "@{}({}:)", name.value, argument_name.value),
        }
    }
}

impl fmt::Display for Document {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut printer = Printer::new(f, PrintOptions::default());
        printer.print_document(self);
        Ok(())
    }
}

impl fmt::Display for Definition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut printer = Printer::new(f, PrintOptions::default());
        printer.print_definition(self);
        Ok(())
    }
}

impl fmt::Display for Type {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut printer = Printer::new(f, PrintOptions::default());
        printer.print_type(self);
        Ok(())
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut printer = Printer::new(f, PrintOptions::default());
        printer.print_value(self);
        Ok(())
    }
}

impl fmt::Display for Directive {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut printer = Printer::new(f, PrintOptions::default());
        printer.write_char('@');
        printer.write_str(&self.name.value);
        printer.print_arguments(&self.arguments);
        Ok(())
    }
}
