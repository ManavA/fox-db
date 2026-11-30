def replacement():
    pass


imported = replacement


def replace(function):
    return replacement


@replace
def decorated():
    pass


def run_decorated():
    decorated()
