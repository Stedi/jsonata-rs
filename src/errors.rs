use std::{char, error, fmt};

use crate::evaluator::value::serialize::serialize_wtf8_json;
use crate::wtf8::Wtf8Buf;

/// User-facing error codes and messages. These codes are defined in the Javascript implementation here:
/// <https://github.com/jsonata-js/jsonata/blob/9e6b8e6d081e34fbd72fe24ccd703afa9248fec5/src/jsonata.js#L1941>
#[derive(Debug, PartialEq)]
#[non_exhaustive]
pub enum Error {
    // Compile time errors
    S0101UnterminatedStringLiteral(usize),
    S0102LexedNumberOutOfRange(usize, String),
    S0103UnsupportedEscape(usize, char),
    S0104InvalidUnicodeEscape(usize),
    S0105UnterminatedQuoteProp(usize),
    S0106UnterminatedComment(usize),
    S0107UnterminatedTemplate(usize, String),
    S0108UnescapedTemplateBrace(usize),
    S0201SyntaxError(usize, String),
    S0202UnexpectedToken(usize, String, String),
    S0204UnknownOperator(usize, String),
    S0203ExpectedTokenBeforeEnd(usize, String),
    S0207UnexpectedEnd(usize),
    S0208InvalidFunctionParam(usize, String),
    S0209InvalidPredicate(usize),
    S0210MultipleGroupBy(usize),
    S0211InvalidUnary(usize, String),
    S0212ExpectedVarLeft(usize),
    S0213InvalidStep(usize, String),
    S0214ExpectedVarRight(usize, String),
    S0215BindingAfterPredicates(usize),
    S0216BindingAfterSort(usize),
    S0217InvalidParent(usize),
    S0301EmptyRegex(usize),
    S0302UnterminatedRegex(usize),
    // This variant is not present in the JS implementation
    S0303InvalidRegex(usize, String),
    S0401InvalidTypeParameter(usize, String),
    S0402ChoiceWithParameterizedType(usize, String),

    // Runtime errors
    D1001NumberOfOutRange(f64, Option<usize>, Option<String>),
    D1002NegatingNonNumeric(usize, String),
    D1004ZeroLengthMatch(usize),
    D1009MultipleKeys(usize, String),
    D1014TransformOutsideCopy(usize),
    D2014RangeOutOfBounds(usize, isize),
    D2016PaddingTooLong(usize, f64),
    D3001StringNotFinite(usize),
    D3010EmptyPattern(usize),
    D3011NegativeLimit(usize),
    D3012InvalidReplacementType(usize),
    D3020NegativeLimit(usize),
    D3030NonNumericCast(usize, String),
    D3040NegativeLimit(usize),
    D3050SecondArguement(String),
    D3060SqrtNegative(usize, String),
    D3061PowUnrepresentable(usize, String, String),
    D3070InvalidDefaultSort(usize),
    D3080PictureTooManySubpictures(usize),
    D3081MultipleDecimalSeparators(usize),
    D3082MultiplePercent(usize),
    D3083MultiplePerMille(usize),
    D3084PercentAndPerMille(usize),
    D3085NoMantissaDigits(usize),
    D3086PassiveBetweenActive(usize),
    D3087GroupingAdjacentDecimal(usize),
    D3088GroupingAtEndOfInteger(usize),
    D3089AdjacentGroupingSeparators(usize),
    D3090IntegerDigitFollowedByOptional(usize),
    D3091FractionOptionalFollowedByDigit(usize),
    D3092PercentWithExponent(usize),
    D3093InvalidExponentDigits(usize),
    D3100InvalidRadix(usize, f64),
    D3120EvalSyntaxError(usize, String),
    D3121EvalDynamicError(usize, String),
    D3130UnsupportedIntegerSequence(usize, String),
    D3131MixedDecimalDigitGroups(usize),
    D3141Assert(usize, String),
    D3137Error(usize, String),
    D3138Error(String),
    D3139Error(String),
    D3138MultipleMatches(usize),
    D3139NoMatch(usize),
    D3110InvalidTimestamp(String),
    D3130UnsupportedSequence(String),
    D3131MixedDigitFamilies,
    D3132UnknownComponent(String),
    D3136MissingDateComponents,
    D3142WidthExceeded(String),
    D3133PictureStringNameModifierError(String),
    D3134TooManyTzDigits(String),
    D3135PictureStringNoClosingBracketError(String),
    D3140MalformedUrl(usize, String, Wtf8Buf),

    // Type errors
    T0410ArgumentNotValid(usize, usize, String, Option<String>),
    T0411IncompatibleContext(usize, usize, String),
    T0412ArgumentMustBeArrayOfType(usize, usize, String, String),
    T1003NonStringKey(usize, String),
    T1005InvokedNonFunctionSuggest(usize, String),
    T1006InvokedNonFunction(usize, String),
    T1007PartialNonFunctionSuggest(usize, String),
    T1008PartialNonFunction(usize),
    T1010InvalidMatcher(usize, String),
    T2001LeftSideNotNumber(usize, String),
    T2002RightSideNotNumber(usize, String),
    T2003LeftSideNotInteger(usize),
    T2004RightSideNotInteger(usize),
    T2006RightSideNotFunction(usize),
    T2007CompareTypeMismatch(usize, String, String),
    T2008InvalidOrderBy(usize),
    T2009BinaryOpMismatch(usize, String, String, String),
    T2010BinaryOpTypes(usize, String),
    T2011UpdateNotObject(usize, String),
    T2012DeleteNotStrings(usize, String),
    T2013BadClone(usize),

    // Expression timebox/depth errors
    U1001StackOverflow,
    U1001Timeout,

    // Features of JSONata this implementation does not support
    U2000PartialApplicationUnsupported(usize),

    // Input parsing and binding errors
    InvalidJson(String),
    InvalidBinding(String),
}

impl error::Error for Error {}

impl Error {
    /**
     * Error codes
     *
     * Sxxxx    - Static errors (compile time)
     * Txxxx    - Type errors
     * Dxxxx    - Dynamic errors (evaluate time)
     *  01xx    - tokenizer
     *  02xx    - parser
     *  03xx    - regex parser
     *  04xx    - function signature parser/evaluator
     *  10xx    - evaluator
     *  20xx    - operators
     *  3xxx    - functions (blocks of 10 for each function)
     */
    pub fn code(&self) -> &str {
        match *self {
            // Compile time errors
            Error::S0101UnterminatedStringLiteral(..) => "S0101",
            Error::S0102LexedNumberOutOfRange(..) => "S0102",
            Error::S0103UnsupportedEscape(..) => "S0103",
            Error::S0104InvalidUnicodeEscape(..) => "S0104",
            Error::S0105UnterminatedQuoteProp(..) => "S0105",
            Error::S0106UnterminatedComment(..) => "S0106",
            Error::S0107UnterminatedTemplate(..) => "S0107",
            Error::S0108UnescapedTemplateBrace(..) => "S0108",
            Error::S0201SyntaxError(..) => "S0201",
            Error::S0202UnexpectedToken(..) => "S0202",
            Error::S0203ExpectedTokenBeforeEnd(..) => "S0203",
            Error::S0204UnknownOperator(..) => "S0204",
            Error::S0207UnexpectedEnd(..) => "S0207",
            Error::S0208InvalidFunctionParam(..) => "S0208",
            Error::S0209InvalidPredicate(..) => "S0209",
            Error::S0210MultipleGroupBy(..) => "S0210",
            Error::S0211InvalidUnary(..) => "S0211",
            Error::S0212ExpectedVarLeft(..) => "S0212",
            Error::S0213InvalidStep(..) => "S0213",
            Error::S0214ExpectedVarRight(..) => "S0214",
            Error::S0215BindingAfterPredicates(..) => "S0215",
            Error::S0216BindingAfterSort(..) => "S0216",
            Error::S0217InvalidParent(..) => "S0217",
            Error::S0301EmptyRegex(..) => "S0301",
            Error::S0302UnterminatedRegex(..) => "S0302",
            Error::S0303InvalidRegex(..) => "S0303",
            Error::S0401InvalidTypeParameter(..) => "S0401",
            Error::S0402ChoiceWithParameterizedType(..) => "S0402",

            // Runtime errors
            Error::D1001NumberOfOutRange(..) => "D1001",
            Error::D1002NegatingNonNumeric(..) => "D1002",
            Error::D1004ZeroLengthMatch(..) => "D1004",
            Error::D1009MultipleKeys(..) => "D1009",
            Error::D1014TransformOutsideCopy(..) => "D1014",
            Error::D2014RangeOutOfBounds(..) => "D2014",
            Error::D2016PaddingTooLong(..) => "D2016",
            Error::D3001StringNotFinite(..) => "D3001",
            Error::D3010EmptyPattern(..) => "D3010",
            Error::D3011NegativeLimit(..) => "D3011",
            Error::D3012InvalidReplacementType(..) => "D3012",
            Error::D3020NegativeLimit(..) => "D3020",
            Error::D3030NonNumericCast(..) => "D3030",
            Error::D3040NegativeLimit(..) => "D3040",
            Error::D3050SecondArguement(..) => "D3050",
            Error::D3060SqrtNegative(..) => "D3060",
            Error::D3061PowUnrepresentable(..) => "D3061",
            Error::D3070InvalidDefaultSort(..) => "D3070",
            Error::D3080PictureTooManySubpictures(..) => "D3080",
            Error::D3081MultipleDecimalSeparators(..) => "D3081",
            Error::D3082MultiplePercent(..) => "D3082",
            Error::D3083MultiplePerMille(..) => "D3083",
            Error::D3084PercentAndPerMille(..) => "D3084",
            Error::D3085NoMantissaDigits(..) => "D3085",
            Error::D3086PassiveBetweenActive(..) => "D3086",
            Error::D3087GroupingAdjacentDecimal(..) => "D3087",
            Error::D3088GroupingAtEndOfInteger(..) => "D3088",
            Error::D3089AdjacentGroupingSeparators(..) => "D3089",
            Error::D3090IntegerDigitFollowedByOptional(..) => "D3090",
            Error::D3091FractionOptionalFollowedByDigit(..) => "D3091",
            Error::D3092PercentWithExponent(..) => "D3092",
            Error::D3093InvalidExponentDigits(..) => "D3093",
            Error::D3100InvalidRadix(..) => "D3100",
            Error::D3110InvalidTimestamp(..) => "D3110",
            Error::D3120EvalSyntaxError(..) => "D3120",
            Error::D3121EvalDynamicError(..) => "D3121",
            Error::D3130UnsupportedSequence(..) => "D3130",
            Error::D3130UnsupportedIntegerSequence(..) => "D3130",
            Error::D3131MixedDigitFamilies => "D3131",
            Error::D3131MixedDecimalDigitGroups(..) => "D3131",
            Error::D3132UnknownComponent(..) => "D3132",
            Error::D3136MissingDateComponents => "D3136",
            Error::D3142WidthExceeded(..) => "D3142",
            Error::D3133PictureStringNameModifierError(..) => "D3133",
            Error::D3134TooManyTzDigits(..) => "D3134",
            Error::D3135PictureStringNoClosingBracketError(..) => "D3135",
            Error::D3140MalformedUrl(..) => "D3140",
            Error::D3141Assert(..) => "D3141",
            Error::D3137Error(..) => "D3137",
            Error::D3138Error(..) | Error::D3138MultipleMatches(..) => "D3138",
            Error::D3139Error(..) | Error::D3139NoMatch(..) => "D3139",

            // Type errors
            Error::T0410ArgumentNotValid(..) => "T0410",
            Error::T0411IncompatibleContext(..) => "T0411",
            Error::T0412ArgumentMustBeArrayOfType(..) => "T0412",
            Error::T1003NonStringKey(..) => "T1003",
            Error::T1005InvokedNonFunctionSuggest(..) => "T1005",
            Error::T1006InvokedNonFunction(..) => "T1006",
            Error::T1007PartialNonFunctionSuggest(..) => "T1007",
            Error::T1008PartialNonFunction(..) => "T1008",
            Error::T1010InvalidMatcher(..) => "T1010",
            Error::T2001LeftSideNotNumber(..) => "T2001",
            Error::T2002RightSideNotNumber(..) => "T2002",
            Error::T2003LeftSideNotInteger(..) => "T2003",
            Error::T2004RightSideNotInteger(..) => "T2004",
            Error::T2006RightSideNotFunction(..) => "T2006",
            Error::T2007CompareTypeMismatch(..) => "T2007",
            Error::T2008InvalidOrderBy(..) => "T2008",
            Error::T2009BinaryOpMismatch(..) => "T2009",
            Error::T2010BinaryOpTypes(..) => "T2010",
            Error::T2011UpdateNotObject(..) => "T2011",
            Error::T2012DeleteNotStrings(..) => "T2012",
            Error::T2013BadClone(..) => "T2013",

            // Expression timebox/depth errors
            Error::U1001StackOverflow => "U1001",
            Error::U1001Timeout => "U1001",

            Error::U2000PartialApplicationUnsupported(..) => "U2000",

            // Input parsing and binding errors
            Error::InvalidJson(..) => "InvalidJson",
            Error::InvalidBinding(..) => "InvalidBinding",
        }
    }

    pub(crate) fn d1001(value: f64) -> Self {
        Self::D1001NumberOfOutRange(value, None, None)
    }

    pub(crate) fn with_location(self, position: usize, token: &str) -> Self {
        match self {
            Self::D1001NumberOfOutRange(value, pos, tok) => Self::D1001NumberOfOutRange(
                value,
                pos.or(Some(position)),
                tok.or_else(|| Some(token.to_string())),
            ),
            other => other,
        }
    }

    /// 1-based character position in the expression, matching JSONata JS `error.position`.
    pub fn position(&self) -> Option<usize> {
        use Error::*;
        match *self {
            S0101UnterminatedStringLiteral(p)
            | S0102LexedNumberOutOfRange(p, _)
            | S0103UnsupportedEscape(p, _)
            | S0104InvalidUnicodeEscape(p)
            | S0105UnterminatedQuoteProp(p)
            | S0106UnterminatedComment(p)
            | S0107UnterminatedTemplate(p, _)
            | S0108UnescapedTemplateBrace(p)
            | S0201SyntaxError(p, _)
            | S0202UnexpectedToken(p, _, _)
            | S0203ExpectedTokenBeforeEnd(p, _)
            | S0204UnknownOperator(p, _)
            | S0207UnexpectedEnd(p)
            | S0208InvalidFunctionParam(p, _)
            | S0209InvalidPredicate(p)
            | S0210MultipleGroupBy(p)
            | S0211InvalidUnary(p, _)
            | S0212ExpectedVarLeft(p)
            | S0213InvalidStep(p, _)
            | S0214ExpectedVarRight(p, _)
            | S0215BindingAfterPredicates(p)
            | S0216BindingAfterSort(p)
            | S0217InvalidParent(p)
            | S0301EmptyRegex(p)
            | S0302UnterminatedRegex(p)
            | S0303InvalidRegex(p, _)
            | S0401InvalidTypeParameter(p, _)
            | S0402ChoiceWithParameterizedType(p, _)
            | D1002NegatingNonNumeric(p, _)
            | D1004ZeroLengthMatch(p)
            | D1009MultipleKeys(p, _)
            | D1014TransformOutsideCopy(p)
            | D2014RangeOutOfBounds(p, _)
            | D2016PaddingTooLong(p, _)
            | D3001StringNotFinite(p)
            | D3010EmptyPattern(p)
            | D3011NegativeLimit(p)
            | D3012InvalidReplacementType(p)
            | D3020NegativeLimit(p)
            | D3030NonNumericCast(p, _)
            | D3040NegativeLimit(p)
            | D3138MultipleMatches(p)
            | D3139NoMatch(p)
            | D3060SqrtNegative(p, _)
            | D3061PowUnrepresentable(p, _, _)
            | D3070InvalidDefaultSort(p)
            | D3080PictureTooManySubpictures(p)
            | D3081MultipleDecimalSeparators(p)
            | D3082MultiplePercent(p)
            | D3083MultiplePerMille(p)
            | D3084PercentAndPerMille(p)
            | D3085NoMantissaDigits(p)
            | D3086PassiveBetweenActive(p)
            | D3087GroupingAdjacentDecimal(p)
            | D3088GroupingAtEndOfInteger(p)
            | D3089AdjacentGroupingSeparators(p)
            | D3090IntegerDigitFollowedByOptional(p)
            | D3091FractionOptionalFollowedByDigit(p)
            | D3092PercentWithExponent(p)
            | D3093InvalidExponentDigits(p)
            | D3100InvalidRadix(p, _)
            | D3120EvalSyntaxError(p, _)
            | D3121EvalDynamicError(p, _)
            | D3130UnsupportedIntegerSequence(p, _)
            | D3131MixedDecimalDigitGroups(p)
            | D3137Error(p, _)
            | D3140MalformedUrl(p, _, _)
            | D3141Assert(p, _)
            | T0410ArgumentNotValid(p, _, _, _)
            | T0411IncompatibleContext(p, _, _)
            | T0412ArgumentMustBeArrayOfType(p, _, _, _)
            | T1003NonStringKey(p, _)
            | T1005InvokedNonFunctionSuggest(p, _)
            | T1006InvokedNonFunction(p, _)
            | T1007PartialNonFunctionSuggest(p, _)
            | T1008PartialNonFunction(p)
            | T1010InvalidMatcher(p, _)
            | T2001LeftSideNotNumber(p, _)
            | T2002RightSideNotNumber(p, _)
            | T2003LeftSideNotInteger(p)
            | T2004RightSideNotInteger(p)
            | T2006RightSideNotFunction(p)
            | T2007CompareTypeMismatch(p, _, _)
            | T2008InvalidOrderBy(p)
            | T2009BinaryOpMismatch(p, _, _, _)
            | T2010BinaryOpTypes(p, _)
            | T2011UpdateNotObject(p, _)
            | T2012DeleteNotStrings(p, _)
            | T2013BadClone(p)
            | U2000PartialApplicationUnsupported(p) => Some(p),
            D1001NumberOfOutRange(_, p, _) => p,
            _ => None,
        }
    }

    /// The token associated with this error, matching JSONata JS `error.token`.
    pub fn token(&self) -> Option<&str> {
        match *self {
            Self::S0201SyntaxError(_, ref t)
            | Self::S0203ExpectedTokenBeforeEnd(_, ref t)
            | Self::S0204UnknownOperator(_, ref t)
            | Self::S0208InvalidFunctionParam(_, ref t)
            | Self::S0211InvalidUnary(_, ref t)
            | Self::S0213InvalidStep(_, ref t)
            | Self::S0214ExpectedVarRight(_, ref t)
            | Self::T0410ArgumentNotValid(_, _, ref t, _)
            | Self::T0411IncompatibleContext(_, _, ref t)
            | Self::T0412ArgumentMustBeArrayOfType(_, _, ref t, _)
            | Self::T1005InvokedNonFunctionSuggest(_, ref t)
            | Self::T1007PartialNonFunctionSuggest(_, ref t)
            | Self::T1010InvalidMatcher(_, ref t)
            | Self::T2001LeftSideNotNumber(_, ref t)
            | Self::T2002RightSideNotNumber(_, ref t)
            | Self::T2009BinaryOpMismatch(_, _, _, ref t)
            | Self::T2010BinaryOpTypes(_, ref t) => Some(t.as_str()),
            Self::S0202UnexpectedToken(_, _, ref actual) => Some(actual.as_str()),
            Self::D1001NumberOfOutRange(_, _, ref t) => t.as_deref(),
            Self::D3040NegativeLimit(_) => Some("match"),
            Self::D3138MultipleMatches(_) | Self::D3139NoMatch(_) => Some("single"),
            Self::D3137Error(..) => Some("error"),
            Self::D3140MalformedUrl(_, ref func, _) => Some(func.as_str()),
            Self::D3141Assert(..) => Some("assert"),
            Self::T1006InvokedNonFunction(_, ref t) if !t.is_empty() => Some(t.as_str()),
            _ => None,
        }
    }

    /// 1-based argument index for signature/argument errors (`T0410`, `T0411`, `T0412`).
    pub fn index(&self) -> Option<usize> {
        match *self {
            Error::T0410ArgumentNotValid(_, i, _, _)
            | Error::T0411IncompatibleContext(_, i, _)
            | Error::T0412ArgumentMustBeArrayOfType(_, i, _, _) => Some(i),
            _ => None,
        }
    }

    /// Function name for URL errors (`D3140`).
    pub fn function_name(&self) -> Option<&str> {
        match *self {
            Error::D3140MalformedUrl(_, ref func, _) => Some(func.as_str()),
            _ => None,
        }
    }

    /// Canonical JSON encoding of the offending value, matching JSONata JS `error.value`.
    pub fn value_json(&self) -> Option<String> {
        match *self {
            Error::T0410ArgumentNotValid(_, _, _, ref v) => v.clone(),
            Error::D3140MalformedUrl(_, _, ref v) => {
                Some(serialize_wtf8_json(v.as_wtf8().as_bytes()))
            }
            _ => None,
        }
    }

    /// Human-readable error message without the `CODE @ POS: ` prefix, matching JSONata JS `error.message`.
    pub fn message(&self) -> String {
        struct Message<'a>(&'a Error);
        impl fmt::Display for Message<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt_message(f)
            }
        }
        Message(self).to_string()
    }

    fn fmt_message(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // These messages come from the Javascript implementation:
        // <https://github.com/jsonata-js/jsonata/blob/9e6b8e6d081e34fbd72fe24ccd703afa9248fec5/src/jsonata.js#L1941>
        match *self {
            // Compile time errors
            Self::S0101UnterminatedStringLiteral(_) =>
                write!(f, "String literal must be terminated by a matching quote"),
            Self::S0102LexedNumberOutOfRange(_, ref n) =>
                write!(f, "Number out of range: {n}"),
            Self::S0103UnsupportedEscape(_, ref c) =>
                write!(f, "Unsupported escape sequence: \\{c}"),
            Self::S0104InvalidUnicodeEscape(_) =>
                write!(f, "The escape sequence \\u must be followed by 4 hex digits"),
            Self::S0105UnterminatedQuoteProp(_) =>
                write!(f, "Quoted property name must be terminated with a backquote (`)"),
            Self::S0106UnterminatedComment(_) =>
                write!(f, "Comment has no closing tag"),
            Self::S0107UnterminatedTemplate(_, ref d) =>
                write!(f, "Template literal must be terminated by `{d}`"),
            Self::S0108UnescapedTemplateBrace(_) =>
                write!(f, "Unescaped `}}` in template literal"),
            Self::S0201SyntaxError(_, ref t) =>
                write!(f, "Syntax error `{t}`"),
            Self::S0202UnexpectedToken(_, ref e, ref a) =>
                write!(f, "Expected `{e}`, got `{a}`"),
            Self::S0203ExpectedTokenBeforeEnd(_, ref t) =>
                write!(f, "Expected `{t}` before end of expression"),
            Self::S0204UnknownOperator(_, ref t) =>
                write!(f, "Unknown operator: `{t}`"),
            Self::S0207UnexpectedEnd(_) =>
                write!(f, "Unexpected end of expression"),
            Self::S0208InvalidFunctionParam(_, ref k) =>
                write!(f, "Parameter `{k}` of function definition must be a variable name (start with $)"),
            Self::S0209InvalidPredicate(_) =>
                write!(f, "A predicate cannot follow a grouping expression in a step"),
            Self::S0210MultipleGroupBy(_) =>
                write!(f, "Each step can only have one grouping expression"),
            Self::S0211InvalidUnary(_, ref k) =>
                write!(f, "The symbol `{k}` cannot be used as a unary operator"),
            Self::S0212ExpectedVarLeft(_) =>
                write!(f, "The left side of `:=` must be a variable name (start with $)"),
            Self::S0213InvalidStep(_, ref k) =>
                write!(f, "The literal value `{k}` cannot be used as a step within a path expression"),
            Self::S0214ExpectedVarRight(_, ref k) =>
                write!(f, "The right side of `{k}` must be a variable name (start with $)"),
            Self::S0215BindingAfterPredicates(_) =>
                write!(f, "A context variable binding must precede any predicates on a step"),
            Self::S0216BindingAfterSort(_) =>
                write!(f, "A context variable binding must precede the 'order-by' clause on a step"),
            Self::S0217InvalidParent(_) =>
                write!(f, "The object representing the 'parent' cannot be derived from this expression"),
            Self::S0301EmptyRegex(_) =>
                write!(f, "Empty regular expressions are not allowed"),
            Self::S0302UnterminatedRegex(_) =>
                write!(f, "No terminating / in regular expression"),
            Self::S0303InvalidRegex(_, ref message) =>
                write!(f, "{message}"),
            Self::S0401InvalidTypeParameter(_, _) =>
                write!(f, "Type parameters can only be applied to functions and arrays"),
            Self::S0402ChoiceWithParameterizedType(_, _) =>
                write!(f, "Choice groups containing parameterized types are not supported"),

            // Runtime errors
            Self::D1001NumberOfOutRange(ref n, _, _) => write!(f, "Number out of range: {n}"),
            Self::D1002NegatingNonNumeric(_, ref v) =>
                write!(f, "Cannot negate a non-numeric value `{v}`"),
            Self::D1004ZeroLengthMatch(_) =>
                write!(f, "Regular expression matches zero length string"),
            Self::D1009MultipleKeys(_, ref k) =>
                write!(f, "Multiple key definitions evaluate to same key: {k}"),
            Self::D1014TransformOutsideCopy(_) =>
                write!(f, "The location in a transform expression can only match objects in the copy that is being transformed"),
            Self::D2014RangeOutOfBounds(_, ref s) =>
                write!(f, "The size of the sequence allocated by the range operator (..) must not exceed 1e7.  Attempted to allocate {s}"),
            Self::D2016PaddingTooLong(_, ref s) =>
                write!(f, "The size of the string requested by the $pad function must not exceed 1e7.  Attempted to allocate {s}."),
            Self::D3001StringNotFinite(_) =>
                write!(f, "Attempting to invoke string function on Infinity or NaN"),
            Self::D3010EmptyPattern(_) =>
                write!(f, "Second argument of replace function cannot be an empty string"),
            Self::D3011NegativeLimit(_) =>
                write!(f, "Fourth argument of replace function must evaluate to a positive number"),
            Self::D3012InvalidReplacementType(_) =>
                write!(f, "Attempted to replace a matched string with a non-string value"),
            Self::D3020NegativeLimit(_) =>
                write!(f, "Third argument of split function must evaluate to a positive number"),
            Self::D3030NonNumericCast(_, ref n) =>
                write!(f, "Unable to cast value to a number: {n}"),
            Self::D3040NegativeLimit(_) =>
                write!(f, "Third argument of match function must evaluate to a positive number"),
            Self::D3050SecondArguement(_) =>
                write!(f, "The second argument of reduce function must be a function with at least two arguments"),
            Self::D3060SqrtNegative(_, ref n) =>
                write!(f, "The sqrt function cannot be applied to a negative number: {n}"),
            Self::D3061PowUnrepresentable(_, ref b, ref e) =>
                write!(f, "The power function has resulted in a value that cannot be represented as a JSON number: base={b}, exponent={e}"),
            Self::D3070InvalidDefaultSort(_) =>
                write!(f, "The single argument form of the sort function can only be applied to an array of strings or an array of numbers.  Use the second argument to specify a comparison function"),
            Self::D3080PictureTooManySubpictures(_) =>
                write!(f, "The picture string must only contain a maximum of two sub-pictures"),
            Self::D3081MultipleDecimalSeparators(_) =>
                write!(f, "The sub-picture must not contain more than one instance of the 'decimal-separator' character"),
            Self::D3082MultiplePercent(_) =>
                write!(f, "The sub-picture must not contain more than one instance of the 'percent' character"),
            Self::D3083MultiplePerMille(_) =>
                write!(f, "The sub-picture must not contain more than one instance of the 'per-mille' character"),
            Self::D3084PercentAndPerMille(_) =>
                write!(f, "The sub-picture must not contain both a 'percent' and a 'per-mille' character"),
            Self::D3085NoMantissaDigits(_) =>
                write!(f, "The mantissa part of a sub-picture must contain at least one character that is either an 'optional digit character' or a member of the 'decimal digit family'"),
            Self::D3086PassiveBetweenActive(_) =>
                write!(f, "The sub-picture must not contain a passive character that is preceded by an active character and that is followed by another active character"),
            Self::D3087GroupingAdjacentDecimal(_) =>
                write!(f, "The sub-picture must not contain a 'grouping-separator' character that appears adjacent to a 'decimal-separator' character"),
            Self::D3088GroupingAtEndOfInteger(_) =>
                write!(f, "The sub-picture must not contain a 'grouping-separator' at the end of the integer part"),
            Self::D3089AdjacentGroupingSeparators(_) =>
                write!(f, "The sub-picture must not contain two adjacent instances of the 'grouping-separator' character"),
            Self::D3090IntegerDigitFollowedByOptional(_) =>
                write!(f, "The integer part of the sub-picture must not contain a member of the 'decimal digit family' that is followed by an instance of the 'optional digit character'"),
            Self::D3091FractionOptionalFollowedByDigit(_) =>
                write!(f, "The fractional part of the sub-picture must not contain an instance of the 'optional digit character' that is followed by a member of the 'decimal digit family'"),
            Self::D3092PercentWithExponent(_) =>
                write!(f, "A sub-picture that contains a 'percent' or 'per-mille' character must not contain a character treated as an 'exponent-separator'"),
            Self::D3093InvalidExponentDigits(_) =>
                write!(f, "The exponent part of the sub-picture must comprise only of one or more characters that are members of the 'decimal digit family'"),
            Self::D3100InvalidRadix(_, ref v) =>
                write!(f, "The radix of the formatBase function must be between 2 and 36.  It was given {v}"),
            Self::D3110InvalidTimestamp(ref m) =>
                write!(f, "The argument of the toMillis function must be an ISO 8601 formatted timestamp. Given {m}"),
            Self::D3120EvalSyntaxError(_, ref v) =>
                write!(f, "Syntax error in expression passed to function eval: {v}"),
            Self::D3121EvalDynamicError(_, ref v) =>
                write!(f, "Dynamic error evaluating the expression passed to function eval: {v}"),
            Self::D3130UnsupportedSequence(ref m) =>
                write!(f, "Formatting or parsing an integer as a sequence starting with {m} is not supported by this implementation"),
            Self::D3130UnsupportedIntegerSequence(_, ref v) =>
                write!(f, "Formatting or parsing an integer as a sequence starting with {v} is not supported by this implementation"),
            Self::D3131MixedDigitFamilies | Self::D3131MixedDecimalDigitGroups(_) =>
                write!(f, "In a decimal digit pattern, all digits must be from the same decimal group"),
            Self::D3132UnknownComponent(ref m) =>
                write!(f, "Unknown component specifier {m} in date/time picture string"),
            Self::D3136MissingDateComponents =>
                write!(f, "The date/time picture string is missing specifiers required to parse the timestamp"),
            Self::D3142WidthExceeded(ref m) =>
                write!(f, "A width modifier in a date/time picture string cannot be greater than 100: {m}"),
            Self::D3133PictureStringNameModifierError(ref m) =>
                write!(f, "The 'name' modifier can only be applied to months and days in the date/time picture string, not {m}"),
            Self::D3134TooManyTzDigits(_) =>
                write!(f, "The timezone integer format specifier cannot have more than four digits"),
            Self::D3135PictureStringNoClosingBracketError(_) =>
                write!(f, "No matching closing bracket ']' in date/time picture string"),
            Self::D3140MalformedUrl(_, ref func, ref v) =>
                write!(f, "Malformed URL passed to ${func}(): {}", serialize_wtf8_json(v.as_wtf8().as_bytes())),
            Self::D3141Assert(_, ref m) | Self::D3137Error(_, ref m) =>
                write!(f, "{m}"),
            Self::D3138Error(_) | Self::D3138MultipleMatches(_) =>
                write!(f, "The $single() function expected exactly 1 matching result.  Instead it matched more."),
            Self::D3139Error(_) | Self::D3139NoMatch(_) =>
                write!(f, "The $single() function expected exactly 1 matching result.  Instead it matched 0."),
            // Type errors
            Self::T0410ArgumentNotValid(_, ref i, ref t, _) =>
                write!(f, "Argument {i} of function \"{t}\" does not match function signature"),
            Self::T0411IncompatibleContext(_, ref i, ref t) =>
                write!(f, "Context value is not a compatible type with argument {i} of function {t}"),
            Self::T0412ArgumentMustBeArrayOfType(_, ref i, ref t, ref ty) =>
                write!(f, "Argument {i} of function {t} must be an array of {ty}"),
            Self::T1003NonStringKey(_, ref v) =>
                write!(f, "Key in object structure must evaluate to a string; got: {v}"),
            Self::T1005InvokedNonFunctionSuggest(_, ref t) =>
                write!(f, "Attempted to invoke a non-function. Did you mean ${t}?"),
            Self::T1006InvokedNonFunction(..) =>
                write!(f, "Attempted to invoke a non-function"),
            Self::T1007PartialNonFunctionSuggest(_, ref t) =>
                write!(f, "Attempted to partially apply a non-function. Did you mean ${t}?"),
            Self::T1008PartialNonFunction(_) =>
                write!(f, "Attempted to partially apply a non-function"),
            Self::T1010InvalidMatcher(_, ref t) =>
                write!(f, "The matcher function argument passed to function {t} does not return the correct object structure"),
            Self::T2001LeftSideNotNumber(_, ref o) =>
                write!(f, "The left side of the \"{o}\" operator must evaluate to a number"),
            Self::T2002RightSideNotNumber(_, ref o) =>
                write!(f, "The right side of the \"{o}\" operator must evaluate to a number"),
            Self::T2003LeftSideNotInteger(_) =>
                write!(f, "The left side of the range operator (..) must evaluate to an integer"),
            Self::T2004RightSideNotInteger(_) =>
                write!(f, "The right side of the range operator (..) must evaluate to an integer"),
            Self::T2006RightSideNotFunction(_) =>
                write!(f, "The right side of the function application operator ~> must be a function"),
            Self::T2007CompareTypeMismatch(_, ref a, ref b) =>
                write!(f, "Type mismatch when comparing values {a} and {b} in order-by clause"),
            Self::T2008InvalidOrderBy(_) =>
                write!(f, "The expressions within an order-by clause must evaluate to numeric or string values"),
            Self::T2009BinaryOpMismatch(_, ref l, ref r, ref o) =>
                write!(f, "The values {l} and {r} either side of operator {o} must be of the same data type"),
            Self::T2010BinaryOpTypes(_, ref o) =>
                write!(f, "The expressions either side of operator `{o}` must evaluate to numeric or string values"),
            Self::T2011UpdateNotObject(_, ref v) =>
                write!(f, "The insert/update clause of the transform expression must evaluate to an object: {v}"),
            Self::T2012DeleteNotStrings(_, ref v) =>
                write!(f, "The delete clause of the transform expression must evaluate to a string or array of strings: {v}"),
            Self::T2013BadClone(_) =>
                write!(f, "The transform expression clones the input object using the $clone() function.  This has been overridden in the current scope by a non-function."),
            // Expression timebox/depth errors
            Self::U1001StackOverflow =>
                write!(f, "Stack overflow error: Check for non-terminating recursive function.  Consider rewriting as tail-recursive."),
            Self::U1001Timeout =>
                write!(f, "Expression evaluation timeout: Check for infinite loop"),
            Self::U2000PartialApplicationUnsupported(_) =>
                write!(f, "Partial function application is not supported"),
            Self::InvalidJson(ref msg) =>
                write!(f, "Invalid JSON input: {msg}"),
            Self::InvalidBinding(ref msg) =>
                write!(f, "Invalid binding value: {msg}"),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::InvalidJson(ref msg) => return write!(f, "Invalid JSON input: {msg}"),
            Self::InvalidBinding(ref msg) => return write!(f, "Invalid binding value: {msg}"),
            _ => {}
        }

        write!(f, "{} @ ", self.code())?;
        if let Some(pos) = self.position() {
            write!(f, "{pos}: ")?;
        }
        self.fmt_message(f)
    }
}

#[cfg(test)]
mod tests {
    use super::Error;
    use crate::Expression;

    #[test]
    fn error_accessors_cover_location_token_message_index_function_and_value() {
        let eval_err = |expr: &str| {
            Expression::parse(expr)
                .and_then(|e| e.evaluate_empty())
                .unwrap_err()
        };

        let d1001_and = eval_err("(1e308 * 10) and true");
        assert_eq!(d1001_and.code(), "D1001");
        assert_eq!(d1001_and.position(), Some(16));
        assert_eq!(d1001_and.token(), Some("and"));
        assert_eq!(d1001_and.index(), None);
        assert_eq!(d1001_and.function_name(), None);
        assert_eq!(d1001_and.value_json(), None);
        assert!(d1001_and.message().contains("Number out of range"));

        let d1001_bare = Error::d1001(f64::INFINITY);
        assert_eq!(d1001_bare.position(), None);
        assert_eq!(d1001_bare.token(), None);

        let t0410_sig = eval_err("(function($a, $b)<n+s:a>{[$a, $b]})(1, 2, true)");
        assert_eq!(t0410_sig.code(), "T0410");
        assert_eq!(t0410_sig.index(), Some(3));
        assert_eq!(t0410_sig.value_json().as_deref(), Some("true"));
        assert_eq!(t0410_sig.token(), Some("function"));

        let t0410_sig_undef = eval_err("(function($a)<s:s>{$a})('x', missing)");
        assert_eq!(t0410_sig_undef.index(), Some(2));
        assert_eq!(t0410_sig_undef.value_json(), None);

        let t0410_builtin = eval_err("1=1 and $contains([''], '')");
        assert_eq!(t0410_builtin.position(), Some(18));
        assert_eq!(t0410_builtin.token(), Some("contains"));
        assert_eq!(t0410_builtin.index(), Some(1));
        assert_eq!(t0410_builtin.value_json().as_deref(), Some("[\"\"]"));
        assert_eq!(
            t0410_builtin.message(),
            "Argument 1 of function \"contains\" does not match function signature"
        );

        let t0410_builtin_undef = eval_err("$contains(missing, 1)");
        assert_eq!(t0410_builtin_undef.index(), Some(2));
        assert_eq!(t0410_builtin_undef.value_json().as_deref(), Some("1"));
        let t0410_builtin_missing_second = eval_err("$uppercase('a', missing)");
        assert_eq!(t0410_builtin_missing_second.index(), Some(2));
        assert_eq!(t0410_builtin_missing_second.value_json(), None);

        let t0410_now = eval_err("$now('[Y0001]', 'badtz')");
        assert_eq!(t0410_now.value_json().as_deref(), Some("\"badtz\""));

        let t0410_transform_extra = eval_err("(|$|{'b': 2}|)({}, 1)");
        assert_eq!(t0410_transform_extra.value_json().as_deref(), Some("1"));
        let t0410_transform_undef = eval_err("(|$|{'b': 2}|)({}, missing)");
        assert_eq!(t0410_transform_undef.value_json(), None);

        let t0410_fmt_opt = eval_err("$formatNumber(1, '0', {'decimal-separator': 1})");
        assert_eq!(t0410_fmt_opt.value_json().as_deref(), Some("1"));

        let t1006_named = eval_err("false or $missing()");
        assert_eq!(t1006_named.code(), "T1006");
        assert_eq!(t1006_named.position(), Some(18));
        assert_eq!(t1006_named.token(), Some("missing"));

        let t1006_anon = eval_err("(1)()");
        assert_eq!(t1006_anon.code(), "T1006");
        assert_eq!(t1006_anon.token(), None);

        let d3137 = eval_err("true and $error('boom')");
        assert_eq!(d3137.code(), "D3137");
        assert_eq!(d3137.position(), Some(16));
        assert_eq!(d3137.token(), Some("error"));
        assert_eq!(d3137.message(), "boom");

        let d3141 = eval_err("$assert(false, 'bad')");
        assert_eq!(d3141.code(), "D3141");
        assert_eq!(d3141.token(), Some("assert"));
        assert_eq!(d3141.message(), "bad");

        let d3140_decode = eval_err("$decodeUrl('%E0%A4%A')");
        assert_eq!(d3140_decode.code(), "D3140");
        assert_eq!(d3140_decode.token(), Some("decodeUrl"));
        assert_eq!(d3140_decode.function_name(), Some("decodeUrl"));
        assert_eq!(d3140_decode.value_json().as_deref(), Some("\"%E0%A4%A\""));
        assert_eq!(
            d3140_decode.message(),
            "Malformed URL passed to $decodeUrl(): \"%E0%A4%A\""
        );

        let d3140_encode = eval_err(r#"$encodeUrl("\ud800")"#);
        assert_eq!(d3140_encode.token(), Some("encodeUrl"));
        assert_eq!(d3140_encode.function_name(), Some("encodeUrl"));
        assert_eq!(d3140_encode.value_json().as_deref(), Some("\"\\ud800\""));

        let s0202 = eval_err("(1 + 2]");
        assert_eq!(s0202.code(), "S0202");
        assert_eq!(s0202.token(), Some("]"));

        let s0214 = eval_err("Account.Order@o.Product");
        assert_eq!(s0214.code(), "S0214");
        assert_eq!(s0214.token(), Some("@"));
    }
}

// "S0205": "Unexpected token: {{token}}",
// "S0206": "Unknown expression type: {{token}}",
// "S0207": "Unexpected end of expression",
// "S0217": "The object representing the 'parent' cannot be derived from this expression",

// "S0301": "Empty regular expressions are not allowed",
// "S0302": "No terminating / in regular expression",
// "S0402": "Choice groups containing parameterized types are not supported",
// "S0401": "Type parameters can only be applied to functions and arrays",
// "S0500": "Attempted to evaluate an expression containing syntax error(s)",
// "D1004": "Regular expression matches zero length string",
// "T1007": "Attempted to partially apply a non-function. Did you mean ${{{token}}}?",
// "T1008": "Attempted to partially apply a non-function",
// // "T1010": "The matcher function argument passed to function {{token}} does not return the correct object structure",
// "D2005": "The left side of := must be a variable name (start with $)",  // defunct - replaced by S0212 parser error
// define_error!(
//     D2014,
//     "The size of the sequence allocated by the range operator (..) must not exceed 1e7.  Attempted to allocate {}",
//     value
// );
// "D3010": "Second argument of replace function cannot be an empty string",
// "D3011": "Fourth argument of replace function must evaluate to a positive number",
// "D3012": "Attempted to replace a matched string with a non-string value",
// "D3020": "Third argument of split function must evaluate to a positive number",
// "D3050": "The second argument of reduce function must be a function with at least two arguments",
// "D3080": "The picture string must only contain a maximum of two sub-pictures",
// "D3081": "The sub-picture must not contain more than one instance of the 'decimal-separator' character",
// "D3082": "The sub-picture must not contain more than one instance of the 'percent' character",
// "D3083": "The sub-picture must not contain more than one instance of the 'per-mille' character",
// "D3084": "The sub-picture must not contain both a 'percent' and a 'per-mille' character",
// "D3085": "The mantissa part of a sub-picture must contain at least one character that is either an 'optional digit character' or a member of the 'decimal digit family'",
// "D3086": "The sub-picture must not contain a passive character that is preceded by an active character and that is followed by another active character",
// "D3087": "The sub-picture must not contain a 'grouping-separator' character that appears adjacent to a 'decimal-separator' character",
// "D3088": "The sub-picture must not contain a 'grouping-separator' at the end of the integer part",
// "D3089": "The sub-picture must not contain two adjacent instances of the 'grouping-separator' character",
// "D3090": "The integer part of the sub-picture must not contain a member of the 'decimal digit family' that is followed by an instance of the 'optional digit character'",
// "D3091": "The fractional part of the sub-picture must not contain an instance of the 'optional digit character' that is followed by a member of the 'decimal digit family'",
// "D3092": "A sub-picture that contains a 'percent' or 'per-mille' character must not contain a character treated as an 'exponent-separator'",
// "D3093": "The exponent part of the sub-picture must comprise only of one or more characters that are members of the 'decimal digit family'",
// "D3100": "The radix of the formatBase function must be between 2 and 36.  It was given {{value}}",
// "D3120": "Syntax error in expression passed to function eval: {{value}}",
// "D3121": "Dynamic error evaluating the expression passed to function eval: {{value}}",
// "D3133": "The 'name' modifier can only be applied to months and days in the date/time picture string, not {{value}}",
// "D3134": "The timezone integer format specifier cannot have more than four digits",
// "D3135": "No matching closing bracket ']' in date/time picture string",
// "D3138": "The $single() function expected exactly 1 matching result.  Instead it matched more.",
// "D3139": "The $single() function expected exactly 1 matching result.  Instead it matched 0.",
// "D3140": "Malformed URL passed to ${{{functionName}}}(): {{value}}",
