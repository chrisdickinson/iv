def slugify(title):
    """Returns `title` as a URL slug: lowercase words joined by hyphens."""
    return title.lower().replace(" ", "-")
