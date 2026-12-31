import os
import time

from robot import SITE, Wrong, ask, later, run

OTHER = os.environ["OTHER_URL"]
BEGAN = time.time()


def says(url, *words):
    _, text = ask("GET", url)
    if not all(word in text for word in words):
        raise Wrong(f"It says '{text}', not {words}.")


def takes_it_back():
    says(f"{SITE}/buy", "takes it back", ".old=0.0")
    says(f"{OTHER}/buy", "takes it back", "up=0.0")


def after_nine_days_as_well():
    later(days=9)
    says(f"{SITE}/", "takes it back", "up=0.0", ".old=9.0")


def after_fifteen_no_more():
    later(days=5, hours=23, minutes=60)
    says(f"{SITE}/new", "too late", "up=0.0", ".old=15.0", ".new=0.0")
    # The stand-in was not started again, and is as much later. So is the test.
    says(f"{OTHER}/", "too late", "up=15.0", ".old=15.0")
    if not 15 <= (time.time() - BEGAN) / 86400 < 15.1:
        raise Wrong("The test itself is not later.")


run(takes_it_back, after_nine_days_as_well, after_fifteen_no_more)
