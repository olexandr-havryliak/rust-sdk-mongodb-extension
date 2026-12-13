FROM python:3.12-slim
WORKDIR /service
RUN pip install --no-cache-dir flask==3.1.2 gunicorn==23.0.0 onnxruntime==1.22.1 tokenizers==0.21.4
ARG MODEL_REVISION=233902d25c440f23af6f7d6e94d2946bac0bee0a
RUN mkdir /model && python -c 'import sys, urllib.request as u; base="https://huggingface.co/cross-encoder/ms-marco-MiniLM-L6-v2/resolve/"+sys.argv[1]+"/"; u.urlretrieve(base+"onnx/model.onnx", "/model/model.onnx"); u.urlretrieve(base+"tokenizer.json", "/model/tokenizer.json")' "$MODEL_REVISION"
COPY server.py .
EXPOSE 8080
CMD ["gunicorn", "--bind=0.0.0.0:8080", "server:create_app()"]
