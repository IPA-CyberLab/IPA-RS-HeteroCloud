# Flash間の公開ポート通信

同じクラスタで稼働するFlash同士で、送信元と受信先の双方が許可した場合に、公開されたTCP・UDPポートを利用できます。送信元は内部公開でも構いません。サービスが異なるVPCに属する場合や、片方がVPC未接続の場合にも設定できます。

コンソールでFlashの作成または編集を開き、「Flash間の公開ポート通信」で送信元の「公開Flashへの送信」と受信先の「他のFlashからの受信」を設定します。サービスの詳細画面で保存した設定を確認できます。

| APIの値 | 許可対象 |
| --- | --- |
| `disabled` | 追加の許可なし（既定） |
| `same_organization` | 同じ組織に所属するサービス |
| `selected` | `service_ids` で指定した1〜64件のサービスUUID |
| `all` | 他組織を含む同じクラスタの全Flashサービス |

相手側の許可も必要です。送信元の `egress.mode` が `disabled` の場合は送信を有効にできません。受信先は `public` でTCPまたはUDPポートを公開する `ip` か `load_balancer` を選びます。`web` は従来どおりHTTPゲートウェイで認証・転送します。

## CLI

```sh
heterocloud flash public-peers "$CLIENT_ID" --egress selected --egress-service "$SERVER_ID"
heterocloud flash public-peers "$SERVER_ID" --ingress selected --ingress-service "$CLIENT_ID"
heterocloud flash public-peers "$SERVER_ID"
```

複数の相手はカンマで区切れます。CLIでは同一組織を `same-organization` と指定します。指定しない方向の設定を維持します。取り消す場合は該当する方向を `disabled` にします。

## API

作成と更新で `spec.public_peers` を指定します。更新時にフィールド全体を省略すると設定を保持します。空オブジェクトを送ると両方向を無効にします。ポリシーだけを更新する場合は、Flashの取得で返された最新の `generation` を使って同じサービスのURLにPUTします。世代が変わった場合は409になるので、再取得して設定を確認してください。

```json
{
  "expected_generation": 1,
  "public_peers": {
    "ingress": {"mode": "disabled"},
    "egress": {"mode": "selected", "service_ids": ["00000000-0000-0000-0000-000000000001"]}
  }
}
```

`public_peers` 内の各方向は省略すると無効になります。既存の許可を保持する場合は両方向を明示してください。詳細は[OpenAPI](../../contracts/api/v1/flash.openapi.json)を参照してください。

## Terraform

`heterocloud_flash_service` の `public_egress_mode` と `public_ingress_mode` で指定します。`selected` の場合はそれぞれ `public_egress_service_ids`、`public_ingress_service_ids` を設定します。相互参照で循環する場合は片方を先に作成し、確定したIDで許可を追加します。

## 通信と反映の確認

外部と同じ公開IP・公開ポートで接続します。例えば公開UDP 30000をコンテナUDP 17777に転送する環境では、クライアントは30000を使います。宛先変換後にNetworkPolicyを適用するクラスタで、指定された相手のPodと公開ポートに対応するコンテナポートを許可します。同じPodの該当ポートへの直接通信も許可されます。

VPCやインターネットの許可は独立しています。公開ポート通信の追加許可を無効にしても、他の経路の既存許可は残ります。IP帯への包括的な許可は追加しません。両サービスの反映後に新しい接続で確認してください。正常稼働中の相手の再評価は通常30秒以内です。UDPは送信成功だけで判断せず、相手での受信やアプリケーションの応答を確認します。
