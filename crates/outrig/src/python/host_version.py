# Shared by host bootstraps, before importing any of the outrig package. Keep this
# parseable on older Python too, so an unsupported interpreter gets the range, not a SyntaxError.
import sys

_outrig_implementation = getattr(getattr(sys, "implementation", None), "name", "unknown")
if _outrig_implementation != "cpython" or not ((3, 12) <= sys.version_info[:2] < (3, 14)):
    raise SystemExit(
        "outrig: host Python " + _outrig_implementation + " "
        + ".".join(str(n) for n in sys.version_info[:3])
        + " is not supported; requires CPython >=3.12,<3.14"
    )
