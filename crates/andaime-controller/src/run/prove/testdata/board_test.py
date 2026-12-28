"""A visitor leaves a note, and it is there."""

import os

from robot import Browser, Wrong, ask, fresh, restart, run

me = Browser()
text = f"hello {fresh('note')}"
found = {}


def the_front_page_leads_to_a_form():
    found["form"] = me.follow(me.open("/"), r"leave a note")


def what_they_write_is_shown():
    page = me.send(found["form"], {"your note": text}, button="leave it")
    if not page.shows(text):
        raise Wrong(f"After sending the form, {page.path} does not show the note; it says '{page.words()}'.")


def it_is_there_after_a_restart():
    restart()
    if not me.open("/notes").shows(text):
        raise Wrong("After a restart, /notes does not show the note any more.")


def the_post_office_got_it_once():
    _, letters = ask("GET", os.environ["POST_URL"] + "/_test/letters")
    if letters.count({"text": text}) != 1:
        raise Wrong(f"The post office got the note {letters.count({'text': text})} times, not once.")


run(
    the_front_page_leads_to_a_form,
    what_they_write_is_shown,
    it_is_there_after_a_restart,
    the_post_office_got_it_once,
)
