"""Schedule two competing candidates, one optional retransmission and one crash."""
import json
import sys

from voter import Voter


def vote(candidate):
    return {"id": "vote:" + candidate, "kind": "workload", "candidate": candidate}


class Election:
    def __init__(self, seed):
        self.term = 1 + seed % 1000
        self.node = "voter-1"
        self.voter = Voter(persist="--forget-vote" not in sys.argv)
        self.first = None
        self.retried = False
        self.restarted = False
        self.done = False

    def actions(self):
        if self.done:
            return []
        if self.first is None:
            return [vote("A"), vote("B")]
        choices = [vote("B" if self.first == "A" else "A")]
        if not self.restarted:
            choices.append({"id": "crash_restart", "kind": "fault"})
        if not self.retried:
            choices.append(vote(self.first))
        return choices

    def step(self, action):
        if action["id"] == "crash_restart":
            self.voter.crash_restart()
            self.restarted = True
            return {"event": "restart"}
        candidate = action["candidate"]
        if self.first is None:
            self.first = candidate
        elif candidate == self.first:
            self.retried = True
        else:
            self.done = True
        reply = self.voter.request(candidate)
        return {"event": "ballot", "candidate": candidate, **reply}

    def response(self, request, observation):
        # Preserve the original candidate in search state even after volatile loss.
        state = [self.first, self.retried, self.restarted, self.done,
                 self.voter.voted_for, self.voter.disk]
        return {
            "protocol": 1, "request_id": request["request_id"],
            "state": json.dumps(state), "enabled": self.actions(), "terminal": self.done,
            "observation": {"term": self.term, "node": self.node, **observation},
            "witnesses": ["rival_after_restart"] if self.restarted and self.done else [],
            "checks": [],
        }


def main():
    for line in sys.stdin:
        request = json.loads(line)
        if request["op"] == "reset":
            election = Election(request["seed"])
            observation = {"event": "start"}
        else:
            observation = election.step(request["action"])
        print(json.dumps(election.response(request, observation)), flush=True)


if __name__ == "__main__":
    main()
