import pytest

import lab


@pytest.fixture
def angie(tmp_path_factory):
    """Starts Angie servers, and looks at how they ended."""
    made = []

    def start(*a, **kw):
        made.append(lab.Angie(tmp_path_factory.mktemp("angie"), *a, **kw))
        return made[-1]
    yield start
    wrong = [e for s in made for e in s.stop()]
    assert not wrong, "\n".join(wrong)


@pytest.fixture
def upstream():
    s = lab.Upstream()
    yield s
    s.close()


@pytest.fixture
def agent(tmp_path_factory):
    made = []

    def start(rules):
        made.append(lab.Agent(tmp_path_factory.mktemp("agent"), rules))
        return made[-1]
    yield start
    for a in made:
        a.stop()
