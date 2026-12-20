FROM python:3.12-slim
ENV PYTHONUNBUFFERED=1 PYTHONDONTWRITEBYTECODE=1
WORKDIR /app
COPY requirements.txt .
RUN python -m pip install --no-cache-dir --disable-pip-version-check -r requirements.txt
COPY --chmod=0644 library_mix.py tidal.py mix_art.py test_library_mix.py test_tidal.py ./
RUN mkdir /data && chown 65532:65532 /data && chmod 700 /data
USER 65532:65532
RUN python -m unittest -q
EXPOSE 5280
CMD ["python", "library_mix.py"]
