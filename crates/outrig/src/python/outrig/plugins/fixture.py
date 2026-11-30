"""Test-only plugin; not embedded in release builds."""

class Fixture:
    def echo(self, value: str) -> str:
        return value


def make() -> Fixture:
    return Fixture()
