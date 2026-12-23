ARG BASE=docker.io/library/python:3.13-alpine
FROM ${BASE}
COPY reader.py /reader.py
USER 1234:1234
ENTRYPOINT ["python3", "-u", "/reader.py"]
