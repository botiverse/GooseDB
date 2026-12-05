# SQL common types

## 3.2 Implicit widening and variadic common types

GooseDB binds a common type for the comparison inputs and result arms of `CASE`, the arguments of `COALESCE`, the operands of an `IN` list, each column of `VALUES`, and each output column of a set operation. Binding uses the original inputs together. Reordering them gives the same result type. An explicitly nested scalar expression contributes its bound result type. A chain of `UNION`, `INTERSECT`, or `EXCEPT` uses the same output types throughout and retains each operator's precedence, parentheses, and `ALL` or `DISTINCT` semantics.

| Input types | Result |
| --- | --- |
| Integers | The smallest integer type whose range includes every input type. A signed integer together with `UInt64` requires `DECIMAL(20,0)`. |
| Integers and decimals, or several decimals | Let `w` be the largest number of integer digits and `s` the largest scale among the original inputs. The result is `DECIMAL(w + s, s)`. Signed and unsigned 32-bit integers need 10 integer digits, `Int64` needs 19, and `UInt64` needs 20. |
| Floating-point types | `Float32` if every typed input is `Float32`, otherwise `Float64` when a `Float64` is present. Mixing a floating-point column with an integer or decimal column requires an explicit cast. |
| Dates and timestamps | UTC microsecond timestamp. GooseDB converts a date to midnight UTC and checks that the result fits the timestamp range. An out-of-range date raises an overflow during execution. |
| Other types | Equal types retain their type. An untyped `NULL` adopts the surrounding type. |

For example, `Int32`, `UInt32`, and `DECIMAL(11,1)` require 10 whole digits and one fractional digit, giving `DECIMAL(11,1)` in every order. Binding just the first two as a separate expression produces `Int64`. That expression, combined with `DECIMAL(11,1)` in an outer expression, requires `DECIMAL(20,1)`.

A literal can adopt a numeric input type when the value fits exactly. A string literal can supply a date or timestamp in a temporal context. A stored string column requires an explicit conversion.

A missing common type raises `T0101`. Decimal precision above 38 raises `T0203` at the input that makes the required width exceed 38. Both errors arise during binding. The date-to-timestamp conversion can fail during execution because `Date32` supports a wider range of days. Optimizer rewrites must preserve that overflow check.

## 3.3 Arithmetic and string operators

| Expression | Result type | Example |
| --- | --- | --- |
| Integer `a / b` | DOUBLE | `-7 / 2` gives `-3.5` |
| Integer `a DIV b` | Common integer type, or DECIMAL(20,0) for a signed integer with UBIGINT | `-7 DIV 2` gives `-3` |
| Integer `a % b` | Common type | `-7 % 2` and `-7 % -2` both give `-1` |
| Decimal divided by decimal or integer | DECIMAL(38, max(left scale, right scale, 6)) | `1.00 / 128` gives `0.007813` |

Integer `/` converts both inputs to DOUBLE. Above 2^53, some integers round to the same floating-point value. Use `DIV` for an exact integer quotient or cast to DECIMAL for a fixed-point quotient. `DIV` truncates toward zero and follows the common type rule for integer arithmetic, including mixed signed and unsigned operands. The quotient of the smallest BIGINT and −1 overflows BIGINT with `DIV`. The corresponding remainder is zero.

Fixed-point division treats integers as having scale zero and rounds to the nearest representable value with ties away from zero. A result with scale `s` has room for `38 - s` integer digits. The scale stays fixed. If the rounded coefficient exceeds 38 digits, the operation raises an overflow error. The reference comparison uses exact rational quotients and the same tie rule.

Integer and fixed-point division by zero raise a division-by-zero error. `TRY(1 / 0)` returns NULL. Floating-point division follows IEEE 754 for signed infinity and NaN.

An integer or decimal column requires an explicit cast to participate in floating-point arithmetic. A numeric literal can take the floating-point type if the conversion preserves its exact value. For example, `1e0 + 9007199254740992` succeeds and `1e0 + 9007199254740993` raises `T0105`.

The `||` operator accepts VARCHAR operands. An untyped NULL takes the VARCHAR type and makes the result NULL. Use an explicit cast when formatting another scalar, for example `'row ' || CAST(id AS VARCHAR)`. Use `->>` to extract text from a VARIANT.
