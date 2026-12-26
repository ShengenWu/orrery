"""Independent, scalar reference for the catalog's published formula notation.

Read the original expressions, evaluate by rows, and compare against the Rust
DSL output on the same synthetic panel. No third-party implementation is used.
"""
from functools import lru_cache
import json
import math
import operator
import re
import sys

NAN = math.nan
FINITE = math.isfinite
TOKEN = re.compile(r"\s*((?:\d+(?:\.\d*)?|\.\d+)(?:[eE][+-]?\d+)?|\$?[A-Za-z_][\w.]*|<=|>=|==|!=|\|\||[()+*/^<>=?:,&;-])")
PRECEDENCE = {"||": 1, "&": 2, "=": 3, "==": 3, "!=": 3, "<": 3, ">": 3,
              "<=": 3, ">=": 3, "+": 4, "-": 4, "*": 5, "/": 5, "^": 6}


class Formula:
    def __init__(self, source):
        source = source.translate(str.maketrans({"？": "?", "：": ":", "–": "-", "−": "-", "，": ","}))
        source = source.replace("./", "/").replace(".*", "*")
        self.tokens = []
        while source.strip():
            match = TOKEN.match(source)
            if not match:
                raise ValueError(f"unrecognized formula near {source[:30]!r}")
            self.tokens.append(match[1])
            source = source[match.end():]
        self.tokens.append("")
        self.pos = 0

    def peek(self):
        return self.tokens[self.pos]

    def take(self, expected=None):
        value = self.peek()
        if not value or (expected is not None and value != expected):
            raise ValueError(f"expected {expected or 'operand'}, got {value!r}")
        self.pos += 1
        return value

    def node(self, level=0):
        token = self.take()
        if token in ("-", "+"):
            value = ("neg", self.node(6)) if token == "-" else self.node(6)
        elif token == "(":
            value = self.node()
            self.take(")")
        elif token[0].isdigit() or token.startswith("."):
            value = ("num", float(token))
        elif self.peek() == "(":
            self.take("(")
            args = [self.node()]
            while self.peek() == ",":
                self.take(",")
                args.append(self.node())
            self.take(")")
            value = ("call", token, tuple(args))
        else:
            value = ("field", token)
        while (precedence := PRECEDENCE.get(self.peek(), 0)) > level:
            op = self.take()
            value = ("binary", op, value, self.node(precedence - (op == "^")))
        if level == 0 and self.peek() == "?":
            self.take("?")
            yes = self.node()
            self.take(":")
            value = ("where", value, yes, self.node())
        return value

    def parse(self):
        tree = self.node()
        if self.peek() == ";":
            self.take(";")
        if self.peek():
            raise ValueError(f"unexpected token {self.peek()!r}")
        return tree


BINARY = {
    "+": operator.add, "-": operator.sub, "*": operator.mul, "/": operator.truediv, "^": math.pow,
    "<": operator.lt, ">": operator.gt, "<=": operator.le, ">=": operator.ge,
    "=": operator.eq, "==": operator.eq, "!=": operator.ne,
}


def mean(values):
    return math.fsum(values) / len(values)


def centered(values):
    center = mean(values)
    return [v - center for v in values]


def std(values):
    return math.sqrt(math.fsum(v * v for v in centered(values)) / (len(values) - 1)) if len(values) >= 2 else NAN


def linear_quantile(values, q):
    values = sorted(values)
    fraction, base = math.modf((len(values) - 1) * q)
    return values[int(base)] if fraction == 0 else values[int(base)] + fraction * (values[int(base) + 1] - values[int(base)])


# Original case-sensitive symbols. Only explicitly published variants are aliases.
ALPHA101_ALIAS = {"Ts_Rank":"ts_rank","Ts_ArgMax":"ts_argmax","Ts_ArgMin":"ts_argmin",
                 "IndNeutralize":"indneutralize","SignedPower":"signedpower","Sign":"sign","Log":"log"}
GTJA_FIELDS = {
    "RET": "CLOSE / DELAY(CLOSE,1) - 1",
    "HD": "HIGH - DELAY(HIGH,1)",
    "LD": "DELAY(LOW,1) - LOW",
    "TR": "MAX(MAX(HIGH-LOW,ABS(HIGH-DELAY(CLOSE,1))),ABS(LOW-DELAY(CLOSE,1)))",
    "DTM": "OPEN<=DELAY(OPEN,1)?0:MAX(HIGH-OPEN,OPEN-DELAY(OPEN,1))",
    "DBM": "OPEN>=DELAY(OPEN,1)?0:MAX(OPEN-LOW,OPEN-DELAY(OPEN,1))",
}


class Reference:
    def __init__(self, panel, library):
        self.library = library
        self.qlib = library == "alpha158"
        self.fields = {name: [NAN if v is None else v for v in values]
                       for name, values in panel["fields"].items()}
        self.members = panel["member"]
        self.n = panel["symbols"]
        self.size = len(self.members)
        self.evaluate = lru_cache(maxsize=1250)(self.evaluate)

    def field(self, name):
        if self.library == "alpha191":
            if name in GTJA_FIELDS:
                return self.evaluate(Formula(GTJA_FIELDS[name]).parse())
            return self.fields[name.lower()]
        if self.library == "alpha101":
            if name == "returns":
                return self.evaluate(Formula("close / delay(close,1) - 1").parse())
            if match := re.fullmatch(r"adv(\d+)", name):
                return self.rolling(
                    "mean", int(match[1]), self.evaluate(Formula("vwap*volume").parse()))
            if name == "cap":
                return self.fields["market_cap"]
            name = name.removeprefix("IndClass.")
        return self.fields[name.removeprefix("$")]

    def evaluate(self, node):
        match node:
            case ("num", value):
                return [value] * self.size
            case ("field", name):
                return self.field(name)
            case ("neg", child):
                return [-v for v in self.evaluate(child)]
            case ("binary", name, left, right):
                def cell(a, b):
                    if name in ("||", "&"):
                        a, b = FINITE(a) and a > 0, FINITE(b) and b > 0
                        return float(a or b) if name == "||" else float(a and b)
                    if not (FINITE(a) and FINITE(b)):
                        return 0.0 if self.qlib and PRECEDENCE[name] == 3 else NAN
                    try:
                        return float(BINARY[name](a, b))
                    except (ValueError, ZeroDivisionError, OverflowError):
                        return NAN
                return [cell(a, b) for a, b in zip(self.evaluate(left), self.evaluate(right))]
            case ("where", cond, yes, no):
                return [NAN if not FINITE(c) else a if c > 0 else b
                        for c, a, b in zip(self.evaluate(cond), self.evaluate(yes), self.evaluate(no))]
            case ("call", name, args):
                return self.call(name, args)
        raise ValueError(f"unexpected node {node!r}")

    def call(self, name, args):
        original_name = name
        if self.library == "alpha101":
            name = ALPHA101_ALIAS.get(name, name)
            if name in ("min", "max") and args[1][0] == "num":
                name = "ts_" + name
        elif self.library == "alpha158":
            name = {"Ref":"delay","Greater":"max","Less":"min","Max":"ts_max","Min":"ts_min",
                    "Rank":"qlib_rank","IdxMax":"idxmax","IdxMin":"idxmin"}.get(name, name.lower())
        else:
            name = {"CORR":"correlation","COVIANCE":"covariance","TSMIN":"ts_min","TSMAX":"ts_max",
                    "HIGHDAY":"ts_argmax","LOWDAY":"ts_argmin","DECAYLINEAR":"decay_linear","TSRANK":"ts_rank",
                    "STD":"stddev"}.get(name, name.lower())
        x = self.evaluate(args[0])
        if name in ("min", "max", "signedpower"):
            y = self.evaluate(args[1])
            fn = {"min": min, "max": max, "signedpower": math.pow}[name]
            def apply(a, b):
                try:
                    return fn(a, b) if FINITE(a) and FINITE(b) else NAN
                except (ValueError, OverflowError):
                    return NAN
            return [apply(a, b) for a, b in zip(x, y)]
        if name in ("abs", "log", "sign"):
            fn = {"abs": abs, "log": lambda v: math.log(v) if v > 0 else NAN,
                  "sign": lambda v: float((v > 0) - (v < 0))}[name]
            return [fn(v) if FINITE(v) else NAN for v in x]
        if name in ("scale", "rank", "indneutralize"):
            y = self.evaluate(args[1]) if len(args) > 1 else None
            return self.cross_section(name, x, y)
        if name in ("delay", "delta"):
            lag = int(args[1][1]) * self.n
            shifted = [NAN] * min(lag, self.size) + x[:max(0, self.size - lag)]
            return shifted if name == "delay" else [a - b for a, b in zip(x, shifted)]
        if name == "regbeta":
            if len(args) not in (2, 3):
                raise ValueError("invalid REGBETA arity")
            if args[1][0:2] == ("call", "SEQUENCE"):
                n = int(args[1][2][0][1])
            elif args[1] == ("field", "SEQUENCE") and len(args) == 3:
                # Numerical candidate only. The catalog excludes this incomplete source expression.
                n = int(args[2][1])
            else:
                raise ValueError("unsupported REGBETA regressor")
            return self.rolling("full_slope", n, x)
        if name == "sma":
            if len(args) != 3:
                raise ValueError("SMA requires three arguments")
            n, m = int(args[1][1]), int(args[2][1])
            return self.smooth(x, n, m)
        if name in ("covariance", "correlation", "corr"):
            return self.rolling(name, int(args[2][1]), x, self.evaluate(args[1]))
        n = int(args[1][1])
        if name == "sumif":
            cond = self.evaluate(args[2])
            return self.rolling("sum", n, [v if c > 0 else 0 if FINITE(c) else NAN for v, c in zip(x, cond)])
        if name == "quantile":
            return self.rolling(name, n, x, q=args[2][1])
        if name in {"rank", "qlib_rank", "ts_rank", "std", "stddev", "ts_min", "ts_max", "ts_argmin",
                    "ts_argmax", "idxmin", "idxmax", "sum", "mean", "count", "decay_linear", "wma",
                    "slope", "rsquare", "resi", "product"}:
            return self.rolling(name, n, x)
        raise ValueError(f"unsupported original operator {original_name!r}")

    def cross_section(self, name, values, other):
        out = [NAN] * self.size
        for start in range(0, self.size, self.n):
            indices = [i for i in range(start, start + self.n) if self.members[i] and FINITE(values[i])]
            if name == "scale":
                norm = math.fsum(abs(values[i]) for i in indices)
                if norm > 0:
                    for i in indices:
                        out[i] = values[i] * (other[i] if other else 1) / norm
            elif name == "rank" and len(indices) >= 2:
                for rank, i in enumerate(sorted(indices, key=values.__getitem__)):
                    out[i] = (rank + 0.5) / len(indices)
            elif name == "indneutralize":
                groups = {}
                for i in indices:
                    groups.setdefault(other[i], []).append(i)
                for group in groups.values():
                    if len(group) >= 2:
                        center = mean([values[i] for i in group])
                        for i in group:
                            out[i] = values[i] - center
        return out

    def smooth(self, values, n, m):
        out = [NAN] * self.size
        for s in range(self.n):
            last = NAN
            for i in range(s, self.size, self.n):
                v = values[i]
                if FINITE(v):
                    last = (m * v + (n - m) * last) / n if FINITE(last) else v
                    out[i] = last
        return out

    def rolling(self, name, n, values, other=None, q=None):
        out = [NAN] * self.size
        for i in range(self.size):
            t, s = divmod(i, self.n)
            if not self.qlib and t + 1 < n:
                continue
            start = max(0, t + 1 - n) * self.n + s
            window = values[start:i+1:self.n]
            points = [(k, v) for k, v in enumerate(window) if FINITE(v)]
            observed = [v for _, v in points]
            minimum = 1 if self.qlib else (n + 1) // 2
            if len(observed) < minimum and name not in ("correlation", "covariance", "ts_rank"):
                continue
            if name in ("correlation", "covariance", "corr"):
                peers = other[start:i+1:self.n]
                pairs = [(a, b) for a, b in zip(window, peers) if FINITE(a) and FINITE(b)]
                if len(pairs) < (2 if self.qlib or name == "covariance" else 3):
                    continue
                a, b = zip(*pairs)
                dx, dy = centered(a), centered(b)
                dot = math.fsum(v * w for v, w in zip(dx, dy))
                if name == "covariance":
                    out[i] = dot / (len(pairs) - 1)
                else:
                    norm = math.sqrt(math.fsum(v*v for v in dx) * math.fsum(v*v for v in dy))
                    if name == "corr" and (std(observed) <= 2e-5 or std([p for p in peers if FINITE(p)]) <= 2e-5):
                        continue
                    if norm > (0 if self.qlib else 1e-12):
                        out[i] = dot / norm
            elif name in ("slope", "rsquare", "resi", "full_slope"):
                if len(points) < 2 or (name == "full_slope" and len(points) < n):
                    continue
                t_values = [k for k, _ in points]
                dt, dy = centered(t_values), centered(observed)
                cross = math.fsum(k * v for k, v in zip(dt, dy))
                tt = math.fsum(k*k for k in dt)
                beta = cross / tt
                if name == "rsquare":
                    if std(observed) > 2e-5:
                        out[i] = (cross / math.sqrt(tt * math.fsum(v*v for v in dy))) ** 2
                elif name == "resi":
                    out[i] = window[-1] - (mean(observed) + beta * (len(window)-1-mean(t_values)))
                else:
                    out[i] = beta
            elif name in ("ts_argmin", "ts_argmax", "idxmin", "idxmax"):
                extreme = min if name.endswith("min") else max
                best = extreme(points, key=lambda pair: pair[1])[0]
                if name.startswith("idx"):
                    out[i] = next((k for k, v in enumerate(window) if not FINITE(v)), best) + 1
                else:
                    out[i] = len(window) - 1 - best
            elif name in ("ts_rank", "qlib_rank") and FINITE(values[i]):
                if name == "qlib_rank" or len(observed) >= 2:
                    less = sum(v < values[i] for v in observed)
                    equal = sum(v == values[i] for v in observed)
                    out[i] = (less + (equal + (name == "qlib_rank")) / 2) / len(observed)
            elif name in ("decay_linear", "wma") and len(observed) == n:
                weights = range(1, n + 1) if name == "decay_linear" else [0.9 ** k for k in reversed(range(n))]
                out[i] = math.fsum(a*b for a,b in zip(window, weights)) / math.fsum(weights)
            elif name == "quantile":
                out[i] = linear_quantile(observed, q)
            elif name in ("std", "stddev"):
                out[i] = std(observed)
            elif name == "mean":
                out[i] = mean(observed)
            elif name == "sum":
                out[i] = math.fsum(observed)
            elif name == "count":
                out[i] = sum(v > 0 for v in observed)
            elif name == "product":
                out[i] = math.prod(observed)
            elif name in ("ts_min", "ts_max"):
                out[i] = (min if name == "ts_min" else max)(observed)
        return out


def compare(actual, expected):
    if len(actual) != len(expected):
        raise ValueError("dimension mismatch")
    count = sum(FINITE(b) for b in expected)
    mask = sum((a is not None) != FINITE(b) for a, b in zip(actual, expected))
    errors = [abs(a-b) for a,b in zip(actual, expected) if a is not None and FINITE(b)]
    peak = max(errors, default=0)
    return {"reference_finite": count, "overlap": len(errors), "mask_mismatches": mask, "max_abs_error": peak,
            "ok": count > 0 and len(errors) > 0 and mask == 0 and peak <= 1e-9}


def main():
    request = json.load(sys.stdin)
    libraries = {}
    results = []
    for row in request["rows"]:
        name = row["library"]
        if name not in libraries:
            libraries[name] = Reference(request["panel"], name)
        try:
            expected = libraries[name].evaluate(Formula(row["formula"]).parse())
            result = compare(row["actual"], expected)
        except (ArithmeticError, IndexError, KeyError, ValueError) as error:
            result = {"ok": False, "reference_error": str(error)}
        result.update(library=name, id=row["id"])
        results.append(result)
    print(json.dumps(results, allow_nan=False))


if __name__ == "__main__":
    main()
