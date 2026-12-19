import sys
import matplotlib
matplotlib.use("Agg")
import matplotlib.pyplot as plt
out = sys.argv[1]
plt.rcParams.update({"font.family": "serif", "font.serif": ["Liberation Serif", "Nimbus Roman"], "font.size": 8})
# Mean RPC time per request in the bridge (B1..B5), microseconds, from the traced runs.
configs = [("TCP", "escape", 4491, 3859), ("UDP", "escape", 4141, 5089),
           ("tcp2", "escape", 1662, 1989), ("tcp2", "length", 967, 990)]
fig, ax = plt.subplots(figsize=(3.3, 1.95), dpi=600)
w = 0.36
for i, (t, f, r, wr) in enumerate(configs):
    for j, (v, label, alpha) in enumerate(((r, "read", 1.0), (wr, "write", 0.45))):
        x = i + (j - 0.5) * (w + 0.03)
        ax.bar(x, v / 1000, w, color="#2f6fd6", alpha=alpha, label=label if i == 0 else None)
        ax.text(x, v / 1000 + 0.08, f"{v/1000:.1f}" if v >= 1000 else f"{v/1000:.2f}", ha="center", va="bottom", fontsize=6.5)
ax.set_xticks(range(len(configs)), [f"{t}\n{f}" for t, f, _, _ in configs])
ax.set_ylabel("ms per request")
ax.set_ylim(0, 5.9)
for s in ("top", "right"):
    ax.spines[s].set_visible(False)
ax.tick_params(axis="x", length=0)
ax.legend(frameon=False, fontsize=7, loc="upper right", ncol=2)
fig.tight_layout(pad=0.3)
fig.savefig(out, dpi=600)
