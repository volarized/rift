"""Keep libtest diagnostics visible when a harness window fills the console limit."""

import unittest
from pathlib import Path

from rift_dev.nextest_run import output_tail

WINDOW = (
    "\n==== failure window: linked workspaces ====\n"
    + "workspace records\n" * 100
    + "==== end of failure window ====\n"
)


class FailureOutputTests(unittest.TestCase):
    def test_panic_before_a_long_window_is_printed_with_its_assertion(self) -> None:
        diagnostic = (
            "thread 'case' (42) panicked at mcp_proxy.rs:650:5:\nquartz is missing"
        )
        output = (
            diagnostic
            + "\nstack backtrace:\nframes\n"
            + WINDOW
            + "Error: connection closed\n"
            + "late log\n" * 10
        )
        console = output_tail(output, 320, Path("report.txt"))
        assert diagnostic in console
        assert "==== end of failure window ====" in console

    def test_returned_error_before_late_process_logs_is_printed(self) -> None:
        diagnostic = (
            "test error: repository foreground exited before serving: exit status: 1"
        )
        output = WINDOW + diagnostic + "\n\n" + "late process log\n" * 50
        console = output_tail(output, 384, Path("report.txt"))
        assert diagnostic in console
        assert console.endswith("late process log\n")
