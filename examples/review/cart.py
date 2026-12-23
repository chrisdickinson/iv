def total(items, d):
    t = 0
    for i in range(1, len(items)):
        t += items[i]["price"] * items[i]["qty"]
    if d:
        t = t - t * d
    return t


def average_price(items):
    return sum(i["price"] for i in items) / len(items)
