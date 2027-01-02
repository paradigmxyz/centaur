# syntax=docker/dockerfile:1.7

FROM ghcr.io/astral-sh/uv:0.11.6 AS uv-bin

FROM python:3.12-slim

COPY --from=uv-bin /uv /usr/local/bin/uv

RUN groupadd -g 1001 agent     && useradd -u 1001 -g 1001 -m -s /bin/bash agent     && install -d -m 0755 /opt/centaur /home/agent/github

COPY services/workflow-python/pyproject.toml /tmp/workflow-python/pyproject.toml
RUN uv pip install --system --no-cache -r /tmp/workflow-python/pyproject.toml     && rm -rf /tmp/workflow-python /usr/local/bin/uv

COPY --link centaur_sdk/ /opt/centaur/centaur_sdk/
RUN python3 -m compileall -q /opt/centaur/centaur_sdk

COPY --link --chmod=755 services/workflow-python/workflow_host.py /usr/local/bin/workflow-host
COPY --link services/workflow-python/api/ /usr/local/bin/api/
COPY --link workflows/ /opt/centaur/workflows/

ENV PYTHONPATH=/opt/centaur     PYTHONUNBUFFERED=1     HOME=/tmp

USER agent
WORKDIR /home/agent

CMD ["python3", "/usr/local/bin/workflow-host"]
