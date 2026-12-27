import store


def line(number):
    order = store.get(number)
    if order is None:
        return f"{number}: no such order"
    return f"{number}: {order['item']}, {order['price']}"
