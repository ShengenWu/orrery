"""Python client for the Quant-Bench engine."""

from .client import QuantBench, QuantBenchError
from .adapter import (
    Adapter,
    AdapterArgs,
    AdapterError,
    Bar,
    BarSink,
    InstrumentEntry,
    MembershipRow,
    ReadRequest,
    SourceDescription,
    bar_schema_with_categories,
    resolve_fields,
    run,
    serve,
)

__version__ = "0.1.0"
__all__ = [
    "Adapter",
    "AdapterArgs",
    "AdapterError",
    "Bar",
    "BarSink",
    "InstrumentEntry",
    "MembershipRow",
    "QuantBench",
    "QuantBenchError",
    "ReadRequest",
    "SourceDescription",
    "bar_schema_with_categories",
    "resolve_fields",
    "run",
    "serve",
    "__version__",
]
