//! Port of `com.carrotsearch.randomizedtesting.Validation`
//! (randomizedtesting 2.9.2, `Validation.java`).

use crate::jdk::exception::runtime;
use crate::jdk::reflect::{jdk_class, modifier, Class, Method};

/// Validation utilities, in chained-call style (`Validation`).
pub(crate) struct Validation;

impl Validation {
    /// `checkThat(Method)`.
    pub(crate) fn check_method(m: &Method) -> MethodValidation<'_> {
        MethodValidation {
            m,
            description: format!("Method {}", m.name()),
        }
    }

    /// `checkThat(Class)`.
    pub(crate) fn check_class(c: &Class) -> ClassValidation<'_> {
        ClassValidation {
            clazz: c,
            description: format!("Class {}", c.name()),
        }
    }
}

/// `Class.toString()` of a parameter type of `m`: `int` for a primitive,
/// `interface <name>` for an interface, `class <name>` for any other, whose
/// name is the JVM descriptor for an array (`class [I`).
fn type_to_string(m: &Method, t: &str) -> String {
    if primitive_descriptor(t).is_some() || t == "void" {
        return t.to_string();
    }
    if let Some(component) = t.strip_suffix("[]") {
        return format!("class [{}", descriptor(component));
    }
    match m.type_class(t) {
        Some(class) => class.to_string(),
        None => format!("class {t}"),
    }
}

/// The JVM descriptor of an array's component type.
fn descriptor(t: &str) -> String {
    match t.strip_suffix("[]") {
        Some(component) => format!("[{}", descriptor(component)),
        None => primitive_descriptor(t).map_or_else(|| format!("L{t};"), str::to_string),
    }
}

/// The JVM descriptor of a primitive type.
fn primitive_descriptor(t: &str) -> Option<&'static str> {
    Some(match t {
        "boolean" => "Z",
        "byte" => "B",
        "char" => "C",
        "short" => "S",
        "int" => "I",
        "long" => "J",
        "float" => "F",
        "double" => "D",
        _ => return None,
    })
}

/// `type.isAssignableFrom(m.getReturnType())`, for the type of `java.base`
/// named `class_name`.
pub(crate) fn returns_assignable_to(m: &Method, class_name: &str) -> bool {
    let returned = m.raw_return_type();
    returned == class_name
        || jdk_class(class_name)
            .zip(m.type_class(returned))
            .is_some_and(|(to, from)| to.is_assignable_from(&from))
}

/// `Validation.MethodValidation`.
pub(crate) struct MethodValidation<'a> {
    m: &'a Method,
    description: String,
}

#[allow(clippy::wrong_self_convention)] // Java's chained `isPublic()`-style checks.
impl MethodValidation<'_> {
    /// `describedAs(message)`.
    pub(crate) fn described_as(mut self, message: impl Into<String>) -> Self {
        self.description = message.into();
        self
    }

    /// `isPublic()`.
    pub(crate) fn is_public(self) -> Self {
        if self.m.get_modifiers() & modifier::PUBLIC == 0 {
            runtime(format!("{} should be public.", self.description));
        }
        self
    }

    /// `hasArgsCount(argsCount)`.
    pub(crate) fn has_args_count(self, args_count: usize) -> Self {
        if self.m.parameter_types().len() != args_count {
            let types: Vec<String> = self
                .m
                .parameter_types()
                .iter()
                .map(|t| type_to_string(self.m, t))
                .collect();
            runtime(format!(
                "{} should have {} parameters and has these: [{}]",
                self.description,
                args_count,
                types.join(", ")
            ));
        }
        self
    }

    /// `isStatic()`.
    pub(crate) fn is_static(self) -> Self {
        if self.m.get_modifiers() & modifier::STATIC == 0 {
            runtime(format!("{} should be static.", self.description));
        }
        self
    }

    /// `isNotStatic()`.
    pub(crate) fn is_not_static(self) -> Self {
        if self.m.get_modifiers() & modifier::STATIC != 0 {
            runtime(format!(
                "{} should be instance method (not static).",
                self.description
            ));
        }
        self
    }

    /// `hasReturnType(clazz)`: the return type is assignable to the type of
    /// `java.base` named `class_name`.
    pub(crate) fn has_return_type(self, class_name: &str) -> Self {
        if !returns_assignable_to(self.m, class_name) {
            runtime(format!(
                "{} should have a return type assignable to: {}",
                self.description, class_name
            ));
        }
        self
    }
}

/// `Validation.ClassValidation`.
pub(crate) struct ClassValidation<'a> {
    clazz: &'a Class,
    description: String,
}

#[allow(clippy::wrong_self_convention)] // Java's chained `isPublic()`-style checks.
impl ClassValidation<'_> {
    /// `describedAs(message)`.
    pub(crate) fn described_as(mut self, message: impl Into<String>) -> Self {
        self.description = message.into();
        self
    }

    /// `isPublic()`.
    pub(crate) fn is_public(self) -> Self {
        if self.clazz.get_modifiers() & modifier::PUBLIC == 0 {
            runtime(format!("{} should be public.", self.description));
        }
        self
    }

    /// `isConcreteClass()`.
    pub(crate) fn is_concrete_class(self) -> Self {
        if self.clazz.get_modifiers() & modifier::INTERFACE != 0 {
            runtime(format!(
                "{} should be a conrete class (not an interface).",
                self.description
            ));
        }
        if self.clazz.get_modifiers() & modifier::ABSTRACT != 0 {
            runtime(format!(
                "{} should be a concrete class (not abstract).",
                self.description
            ));
        }
        self
    }

    /// `hasPublicNoArgsConstructor()`.
    #[allow(dead_code)] // Java declares it; the runner never calls it.
    pub(crate) fn has_public_no_args_constructor(self) {
        if !self
            .clazz
            .constructors()
            .iter()
            .any(|c| c.parameter_types().is_empty())
        {
            runtime(format!(
                "{} should have a public parameterless constructor.",
                self.description
            ));
        }
    }
}
