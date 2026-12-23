"""A single voter in one election term. The disk is modeled in memory."""


class Voter:
    def __init__(self, persist):
        self.persist = persist
        self.disk = None
        self.voted_for = None

    def request(self, candidate):
        if self.voted_for is None:
            self.voted_for = candidate
            if self.persist:
                self.disk = candidate
        return {"granted": self.voted_for == candidate, "voted_for": self.voted_for}

    def crash_restart(self):
        self.voted_for = self.disk
