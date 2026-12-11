import { createHash } from 'node:crypto'
import { spawnSync } from 'node:child_process'
import { createReadStream, createWriteStream, existsSync, mkdirSync, renameSync, rmSync, statSync } from 'node:fs'
import { Readable } from 'node:stream'
import { pipeline } from 'node:stream/promises'
import { fileURLToPath } from 'node:url'
import path from 'node:path'

const projectRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..')
const root = path.join(projectRoot, 'src-tauri', 'resources', 'speech-models')
const models = [
  { repo: 'csukuangfj/sherpa-onnx-streaming-zipformer-en-20M-2023-02-17', revision: 'd42f2d9f7ca24806fb667456a18a9f1b60f70d16', name: 'encoder-epoch-99-avg-1.int8.onnx', minimumBytes: 42_000_000 },
  { repo: 'csukuangfj/sherpa-onnx-streaming-zipformer-en-20M-2023-02-17', revision: 'd42f2d9f7ca24806fb667456a18a9f1b60f70d16', name: 'decoder-epoch-99-avg-1.onnx', minimumBytes: 530_000 },
  { repo: 'csukuangfj/sherpa-onnx-streaming-zipformer-en-20M-2023-02-17', revision: 'd42f2d9f7ca24806fb667456a18a9f1b60f70d16', name: 'joiner-epoch-99-avg-1.int8.onnx', minimumBytes: 250_000 },
  { repo: 'csukuangfj/sherpa-onnx-streaming-zipformer-en-20M-2023-02-17', revision: 'd42f2d9f7ca24806fb667456a18a9f1b60f70d16', name: 'tokens.txt', minimumBytes: 5_000 },
]

mkdirSync(root, { recursive: true })
for (const model of models) await prepare(model)
prepareQwen()
console.log(`Offline speech models ready in ${root}`)

function prepareQwen() {
  const name = 'sherpa-onnx-qwen3-asr-0.6B-int8-2026-03-25'
  const candidateRoot = path.join(projectRoot, 'speech-model-candidates', name)
  const modelDir = path.join(candidateRoot, name)
  const files = ['conv_frontend.onnx', 'encoder.int8.onnx', 'decoder.int8.onnx', 'tokenizer/vocab.json', 'tokenizer/merges.txt', 'tokenizer/tokenizer_config.json']
  if (files.every((file) => existsSync(path.join(modelDir, file)))) return
  const archive = path.join(projectRoot, `${name}.tar`, `${name}.tar`)
  if (!existsSync(archive)) throw new Error(`Qwen3 ASR files are missing. Place the downloaded archive at ${archive}.`)
  mkdirSync(candidateRoot, { recursive: true })
  const entries = files.map((file) => `${name}/${file}`)
  const result = spawnSync(process.platform === 'win32' ? 'tar.exe' : 'tar', ['-xf', archive, '-C', candidateRoot, ...entries], { stdio: 'inherit' })
  if (result.error || result.status !== 0 || !files.every((file) => existsSync(path.join(modelDir, file)))) {
    throw result.error ?? new Error('Could not extract the Qwen3 ASR model archive.')
  }
}

async function prepare({ repo, revision, name, minimumBytes, sha256 }) {
  const destination = path.join(root, name)
  if (await validFile(destination, minimumBytes, sha256)) return
  const temporary = `${destination}.download`
  let ready = false
  for (let attempt = 1; attempt <= 8 && !ready; attempt += 1) {
    const offset = fileSize(temporary)
    try {
      console.log(`Downloading ${name} from ${(offset / 1_000_000).toFixed(1)} MB (attempt ${attempt}/8)…`)
      const url = `https://huggingface.co/${repo}/resolve/${revision}/${name}`
      const response = await fetch(url, { headers: offset ? { Range: `bytes=${offset}-` } : undefined, signal: AbortSignal.timeout(300_000) })
      if (![200, 206].includes(response.status) || !response.body) throw new Error(`HTTP ${response.status}`)
      const append = offset > 0 && response.status === 206
      const contentRange = response.headers.get('content-range')
      if (append && !contentRange?.startsWith(`bytes ${offset}-`)) throw new Error('The server returned an invalid resume range.')
      const expectedSize = Number(contentRange?.split('/')[1] ?? response.headers.get('content-length'))
      if (!append) rmSync(temporary, { force: true })
      await pipeline(Readable.fromWeb(response.body), createWriteStream(temporary, { flags: append ? 'a' : 'w' }))
      const size = fileSize(temporary)
      if (size < minimumBytes || (Number.isFinite(expectedSize) && expectedSize > 0 && size < expectedSize)) {
        throw new Error(`Downloaded ${size} bytes; expected at least ${Math.max(minimumBytes, expectedSize || 0)}.`)
      }
      if (sha256 && await hashFile(temporary) !== sha256) {
        rmSync(temporary, { force: true })
        throw new Error('The model checksum did not match its pinned SHA-256.')
      }
      ready = true
    } catch (error) {
      try {
        if (!await validFile(temporary, minimumBytes, sha256)) {
          downloadWithPython(`https://huggingface.co/${repo}/resolve/${revision}/${name}`, temporary, fileSize(temporary))
          if (!await validFile(temporary, minimumBytes, sha256)) throw new Error('The downloaded model failed its size or checksum check.')
        }
        ready = true
      } catch (fallbackError) {
        console.warn(`HTTPS fallback failed: ${fallbackError}`)
      }
      if (ready) break
      if (attempt === 8) throw new Error(`Could not prepare ${name} after 8 resumable attempts: ${error}`)
      console.warn(`Download interrupted; keeping partial data and retrying: ${error}`)
      await new Promise((resolve) => setTimeout(resolve, Math.min(attempt * 2_000, 10_000)))
    }
  }
  renameSync(temporary, destination)
  console.log(`Prepared ${name} (${(statSync(destination).size / 1_000_000).toFixed(1)} MB)`)
}

function downloadWithPython(url, destination, offset) {
  const source = `import shutil,sys,urllib.request\nu,path,offset=sys.argv[1],sys.argv[2],int(sys.argv[3])\nheaders={'Range':f'bytes={offset}-'} if offset else {}\nrequest=urllib.request.Request(u,headers=headers)\nwith urllib.request.urlopen(request,timeout=300) as response:\n append=offset>0 and response.status==206\n if append and not response.headers.get('Content-Range','').startswith(f'bytes {offset}-'): raise RuntimeError('Invalid resume range')\n with open(path,'ab' if append else 'wb') as output: shutil.copyfileobj(response,output,1024*1024)`
  const python = process.platform === 'win32' ? 'python' : 'python3'
  const result = spawnSync(python, ['-c', source, url, destination, String(offset)], { stdio: 'inherit', timeout: 300_000 })
  if (result.error || result.status !== 0) throw result.error ?? new Error(`${python} exited with code ${result.status}`)
}

async function hashFile(file) {
  const hash = createHash('sha256')
  for await (const chunk of createReadStream(file)) hash.update(chunk)
  return hash.digest('hex')
}

async function validFile(file, minimumBytes, sha256) {
  if (fileSize(file) < minimumBytes) return false
  return !sha256 || await hashFile(file) === sha256
}

function fileSize(file) {
  try { return statSync(file).size }
  catch { return 0 }
}

