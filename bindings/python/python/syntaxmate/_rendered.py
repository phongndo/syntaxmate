"""The ``str`` subclass that ``Highlighter.html`` and ``Highlighter.ansi`` return."""

from __future__ import annotations

__all__ = ["Rendered"]


class Rendered(str):
    """Rendered HTML or ANSI text that also reports whether highlighting finished.

    It is an ordinary ``str`` in every other respect. Operations that build a
    new string, such as ``+``, slicing, or ``strip()``, return a plain ``str``
    without ``complete``.
    """

    _complete: bool

    def __new__(cls, text: str = "", complete: bool = True) -> Rendered:
        self = super().__new__(cls, text)
        self._complete = complete
        return self

    @property
    def complete(self) -> bool:
        """Whether tokenization finished within resource limits.

        ``False`` means a limit, such as the maximum line length, left part of
        the source unhighlighted; that text is still present, in the default style.
        """
        return self._complete
