ORDERS = {
    1: {"item": "lamp", "price": 30},
    2: {"item": "chair", "price": 85},
}


def get(number):
    """The order with this number, or None."""
    return ORDERS.get(number)


def total(numbers):
    return sum(get(n)["price"] for n in numbers if get(n))
