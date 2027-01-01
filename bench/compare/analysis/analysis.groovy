// The whole message, as analysis.js (ExecuteGroovyScript).
import groovy.json.JsonOutput
import groovy.json.JsonSlurper
import groovy.transform.CompileStatic

@CompileStatic
class Analysis {
  static final double[][] REFS = references()

  static double[][] references() {
    double[][] all = new double[500][512]
    for (int j = 0; j < 500; j++) {
      int centre = (j * 37) % 512, width = 4 + (j % 13)
      double[] r = all[j]
      double sum = 0
      for (int k = 0; k < 512; k++) {
        double z = ((double) (k - centre)) / (double) width
        r[k] = Math.exp(-z * z)
        sum += r[k]
      }
      for (int k = 0; k < 512; k++) r[k] = r[k] / sum
    }
    return all
  }

  static double[] analyse(List samples) {
    int n = 1024
    double[] s = new double[n], re = new double[n], im = new double[n]
    double mean = 0, m2 = 0, m4 = 0
    for (int i = 0; i < n; i++) {
      s[i] = ((Number) samples.get(i)).doubleValue()
      mean += s[i]
    }
    mean = mean / n
    for (int i = 0; i < n; i++) {
      double d = s[i] - mean
      m2 += d * d
      m4 += d * d * d * d
      int r = 0
      for (int b = 0; b < 10; b++) r |= ((i >> b) & 1) << (9 - b)
      re[r] = d * (0.5d - 0.5d * Math.cos(2 * Math.PI * i / n))
    }
    for (int size = 2; size <= n; size *= 2) {
      int half = size >> 1
      for (int j = 0; j < half; j++) {
        double wr = Math.cos(-2 * Math.PI * j / size), wi = Math.sin(-2 * Math.PI * j / size)
        for (int a = j; a < n; a += size) {
          int b = a + half
          double tr = re[b] * wr - im[b] * wi, ti = re[b] * wi + im[b] * wr
          re[b] = re[a] - tr
          im[b] = im[a] - ti
          re[a] = re[a] + tr
          im[a] = im[a] + ti
        }
      }
    }
    double[] q = new double[512]
    double sum = 0
    for (int k = 0; k < 512; k++) {
      q[k] = re[k] * re[k] + im[k] * im[k]
      sum += q[k]
    }
    for (int k = 0; k < 512; k++) q[k] = q[k] / sum
    int nearest = 0
    double distance = Double.MAX_VALUE
    for (int j = 0; j < 500; j++) {
      double[] r = REFS[j]
      double d = 0
      for (int k = 0; k < 512; k++) {
        double e = q[k] - r[k]
        d += e * e
      }
      if (d < distance) {
        distance = d
        nearest = j
      }
    }
    return [Math.sqrt(m2 / n), n * m4 / (m2 * m2), (double) nearest, distance] as double[]
  }

  static String run(String text) {
    Map p = (Map) new JsonSlurper().parseText(text)
    double sum = 0, kurtosis = 0
    List<Integer> nearest = []
    for (String axis : ['x', 'y', 'z']) {
      double[] a = analyse((List) p.get(axis))
      sum += a[3]
      kurtosis = Math.max(kurtosis, a[1])
      nearest.add((int) a[2])
    }
    return JsonOutput.toJson([device: p.device, t: p.t, v: p.v, score: sum + kurtosis / 3, nearest: nearest])
  }
}

def file = session.get()
if (!file) return
def text = file.read().getText('UTF-8')
file.write('UTF-8', Analysis.run(text))
session.transfer(file, REL_SUCCESS)
