<p align="center"><img src="assets/icon/muhatap-256.png" width="112" alt="Muhatap"></p>

<h1 align="center">Muhatap</h1>

<p align="center"><b>Kimi, neden aradığını ve son konuşmada ne konuştuğunu bil.</b><br>
Android telefonun için bilgisayar ekranında arayan kartı, canlı görüşme dökümü ve takip listesi.</p>

<p align="center"><a href="README.md">English</a></p>

> **Beta sürümü.** Muhatap küçük bir satış ofisinde her gün kullanılıyor ama az sayıda telefonda denendi.
> Kendi telefonunda nelerin çalıştığını [bildirirsen](https://github.com/kemalbal/Muhatap/issues/new/choose)
> çok yardımı olur.

<p align="center">
<img src="docs/images/list.png" width="49%" alt="Bugünün listesi: kimi, neden araman gerektiği">
<img src="docs/images/contact.png" width="49%" alt="Açılmış bir kişi: geçmişi ve temastan sonraki form">
</p>
<p align="center">
<img src="docs/images/call-card.png" width="30%" alt="Canlı dökümüyle arayan kartı">
<img src="docs/images/import.png" width="45%" alt="Var olan bir CSV listesini sütunlarını tıklayarak içe aktarma">
</p>
<p align="center"><sub>Görüntülerdeki kişiler uydurmadır.</sub></p>

## Ne yapar

- **Bugün kimi, neden araman gerektiğini söyleyen liste.** Her kişide listede olma nedeni ("WhatsApp'tan yazdı,
  cevap verilmedi", "3. deneme; önceki ikisi açılmadı", "9 gündür ses yok"), en son ne zaman, hangi kanaldan ve ne
  konuşulduğu görünür. Sözü verilen gün, cevap bekleyen mesaj ve takipler en üsttedir; soğumuş adaylar bir anda değil,
  günde birkaç kişi olarak geri gelir.
- **Her aramada arayan kartı.** Telefon çalınca ya da sen arayınca kişinin kartı bilgisayarda açılır: durum, son
  temas, sonraki adım. Kayıtlı olmayan numara tek tıkla eklenir.
- **Canlı döküm.** Görüşmenin iki tarafı ayrı kanallara kaydedilir ve konuşurken yazıya dökülür. Döküm kendi
  bilgisayarında, [whisper.cpp](https://github.com/ggml-org/whisper.cpp) ile yapılır (NVIDIA ekran kartı varsa o
  kullanılır). Görüşme bitince konuşanları ayıran daha temiz bir döküm gelir. *Kişisel* diye işaretlediğin numaralar
  hiç yazıya dökülmez; kişilerinde de yoksa kart da açmaz.
- **Görüşmeden sonra tek form.** Ulaştım ya da ulaşamadım, sonuç, not, sonraki tarih (boş bırakırsan kurallar seçer)
  ve durum. Sonuç durumu kendisi değiştirir ("Randevu verildi" → *randevu*).
- **Listen senin kalır.** Kişiler Excel'de de açabileceğin bir CSV dosyasıdır. Var olan listeni içe aktarır,
  sütunlarını eşlersin; iki yerde de çalışmaya devam edersin.
- **Telefonsuz da çalışır.** O zaman Muhatap notlu ve WhatsApp bağlantılı bir takip listesidir; aramayı sen yaparsın.
- **Kodlama ajanları için.** Komut satırı (`muhatap-cli`) ile Claude Code, Codex ya da bir betik kişi arar, döküm
  okur, arama kaydeder, bugünkü listeyi görür.
- **Türkçe ve İngilizce** arayüz. Genel satış ve emlak profilleri; durumlar, sonuçlar ve takip aralıkları
  değiştirilebilir. Türkçe arayüzle görüşmeler Türkçe, İngilizce arayüzle dil kendiliğinden tanınarak yazıya dökülür;
  dili Ayarlar > Yazıya dökme belirler.

Telefona uygulama kurulmaz: Muhatap Android'in *kablosuz hata ayıklama* özelliğiyle bağlanır ve bu kabukta küçük
bir yardımcı çalıştırır. Hesap yok, bulut yok, kullanım verisi yok: görüşmelerin ve kişilerin bilgisayarında kalır
(senin seçebileceğin iki istisna [Gizlilik](#gizlilik-ve-yasal-uyarı) bölümünde).

## Kurulum

Gerekenler: Windows 10 ya da 11 (64 bit); aramalar için aynı Wi-Fi ağında Android 12 ya da üstü bir telefon.

1. [Son sürümden](https://github.com/kemalbal/Muhatap/releases) `Muhatap-<sürüm>-windows-x64.zip` dosyasını indir.
2. Yazabildiğin, yalnız ona ayrılmış bir klasöre aç; örneğin `%LOCALAPPDATA%\Programs\Muhatap` ya da
   `Belgeler\Muhatap`. Muhatap'ın gerek duyduğu ve kaydettiği her şey bu klasörde durur (Program Files gibi
   Windows'un koruduğu bir klasörde ayarlar `%APPDATA%\Muhatap`, geri kalanı `%LOCALAPPDATA%\Muhatap` altında durur).
3. `muhatap.exe`'yi çalıştır. Programlar henüz dijital imzalı değil; Windows *Windows bilgisayarınızı korudu* derse
   *Ek bilgi* → *Yine de çalıştır* seç.
4. Kurulum dili, işini ve telefon kullanıp kullanmayacağını sorar; sonra gerekenleri ilerleme çubuğuyla indirir
   (NVIDIA ekran kartı olmayan bilgisayarda yaklaşık 0,2 GB, olanda yaklaşık 1,3 GB: Google'dan Android
   platform-tools, whisper.cpp motoru ve bir konuşma modeli).
5. Telefonla kullanacaksan: telefonda *Yapım numarası*'na yedi kez dokun (*Geliştirici seçenekleri* açılır). Bu
   satır *Ayarlar → Telefon hakkında* altındadır, Samsung'da *Yazılım bilgileri*'nde; menü adları markaya göre
   değişir. Sonra *Geliştirici seçenekleri → Kablosuz hata ayıklama → Cihazı QR kodu ile eşle*'ye gir, Muhatap'ın
   Telefon sekmesinde *Eşleştirmeyi başlat*'a bas ve çıkan kodu okut.

Pencereyi kapatınca Muhatap sistem tepsisinde çalışmaya devam eder, aramalar kartı yine açar. Tamamen kapatmak için
tepsi simgesinin menüsünden *Çık*'ı seç.

### Güncelleme

Muhatap açılışta ve altı saatte bir bu deponun sürümlerine bakar; yeni sürüm çıkınca *Güncelle* düğmesi belirir.
Sen basmadan, görüşme sürerken ve indirilen dosya yayımlanan SHA-256 ile eşleşmeden hiçbir şey kurulmaz. Yeni sürüm
açılmazsa Muhatap eskisine döner. Ayarların, verin ve indirdiklerin hiç değişmez.

## Kişilerin

Muhatap bir CSV dosyasıyla çalışır. Boş başlayıp arayanları ekleyebilir ya da *Listeyi içe aktar* ile (Kişiler sekmesi
boşken orada, her zaman Ayarlar > Kişi listesi'nde) var olan listeni alabilirsin: CSV'yi seç (Excel'de *Farklı kaydet
→ CSV UTF-8*), hangi sütunun telefon, ad, durum vb. olduğunu kontrol et ve kaydet. Dosya yerinde kalır; Excel ve başka
araçlar onu kullanmaya devam eder. Muhatap yalnız gerektiğinde sütun ekler (ör. sonraki arama tarihi).

Aramalar, notlar ve dökümler Muhatap'ın `data` klasöründe durur (`calls.csv`, `notes.csv` ve her görüşme için ses ve
dökümlerin olduğu bir klasör). Ayarlar > Genel > Gelişmiş'ten Muhatap başka bir veri klasörüne (ör. eşitlenen bir
klasöre) yöneltilebilir. Dosyalar taşınmaz: önce `data` içindekileri oraya kopyala.

### "Bugün" listesi nasıl oluşur

Bir kişi bugün aranacaklara şu sırayla, ilk uyan kuralla girer:

1. aradı ya da yazdı, henüz dönülmedi;
2. söz verdiğin gün geldi (randevuda bir gün önce, teyit için);
3. yeni, henüz kimse konuşmadı;
4. denemelerin açılmadı: 0., 1., 3., 5., 8. ve 14. günlerde yeniden; sonra liste bırakmayı ya da beklemeye almayı
   önerir;
5. konuştunuz ve ses kesildi: duruma göre, ör. son konuşmadan 7, 21 ve 45 gün sonra.

Profilde bir bekleme durumu varsa (emlak profilinde *beklemede*), beklemedeki kişiler için 30, 60 ve 90. günde, sonra
her 90 günde bir mesaj hatırlatması gelir; vakti gelen hatırlatma *Bugün*'de değil, *Bekleyen* sekmesinde en üstte
görünür. Bunların hiçbirine uymayanlar (eski listeler, soğumuş adaylar) *Eski adaylar*'da bekler; her gün beşi
*Bugün*'e eklenir. Kapanmış durumlar, kişi yeniden aramadıkça ya da yazmadıkça (1. kural) hiç aranmaz. Bütün bu
sayılar `config.toml`'daki profildedir ([config.example.toml](config.example.toml)).

Temas geçmişini başka bir yerde tutuyorsan (WhatsApp dökümü, CRM çıktısı) `[history]` bölümünde `file`'ı o CSV'ye,
`contact`'ı kişi kimliğinin ya da telefon numarasının olduğu sütuna yaz; Muhatap onu da okur, hiç yazmaz.

## Gizlilik ve yasal uyarı

Muhatap telefon görüşmelerini kaydeder. **Türkiye dahil birçok ülkede kaydetmeden önce karşı tarafın rızası gerekir
(TCK 133. madde, KVKK): bilgilendir, kabul ederse kaydet.** Bu senin sorumluluğundadır.

Bütün ses, döküm, not ve kişiler bilgisayarında, Muhatap'ın klasöründe kalır. İnternet trafiği yalnız kurulumda ya
da başka bir model seçtiğinde yayımcılarından (Google, GitHub, Hugging Face) yapılan indirmeler ve bu deponun
sürümlerine bakan güncelleme denetimidir. Telefon bağlantısı kendi Wi-Fi ağında kalır. Günlük dosyası telefon
numaralarını maskeler. İki istisnayı sen seçersin: Ayarlar > Yazıya dökme'de bir özet komutu girersen her döküm o
komuta gider, komut onu nereye gönderiyorsa oraya; `muhatap-cli` çalıştırmasına izin verdiğin bir kodlama ajanı
(Claude Code, Codex) okuduğunu kendi hizmetine gönderir.

## Kodlama ajanları için komut satırı

`muhatap-cli <komut>` (`muhatap.exe`'nin yanında) aynı dosyalarla, uygulama kapalıyken de çalışır: `list --due`,
`find`, `show`, `calls`, `transcript`, `set`, `note`, `log`, `fix`, `add`, `whatsapp`, `statuses`; `call` ve `status`
çalışan uygulamaya bağlanır. Her komut `--json` alır; `muhatap-cli help` hepsini listeler. Ayarlar > Ajanlar,
Claude Code ya da Codex'e bu komutları öğreten bir skill kurabilir (bir şey yazmadan önce sorar).

## Geliştirme ve katkı

[CONTRIBUTING.md](CONTRIBUTING.md)'ye bakın. Kısaca: `cargo run -- --demo` telefonsuz sahte bir arama açar,
`cargo run --example ui_preview -- list` arayüzü uydurma verilerle gösterir. Tasarım notları
[docs/design.md](docs/design.md)'dedir.

## Lisans

Muhatap özgür yazılımdır: GNU Genel Kamu Lisansı v3.0 ya da sonrası ([LICENSE](LICENSE)). Üçüncü taraf bileşenler ve
lisansları [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md)'dedir.
