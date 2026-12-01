"""Socket and context-manager adapters for the Rust runtime wire bindings."""
from contextlib import contextmanager, closing

import _aileron_runtime_wire as native


def attachments():
    return closing(native.Attachments())


def write_frame(channel, frame, files=None):
    native.write_frame(channel.fileno(), frame, files if files is not None else native.Attachments())


def call(channel, request):
    native.call(channel.fileno(), request)


@contextmanager
def read_frame(channel):
    frame, files = native.read_frame(channel.fileno())
    with closing(files):
        yield frame, files


def requests(channel):
    while (request := native.next_request(channel.fileno())) is not None:
        yield request


def next_event(channel):
    return native.next_event(channel.fileno())


def reply(channel, event):
    native.reply(channel.fileno(), event)
