using System;

namespace VolTech.Client.Auth
{
    /// <summary>
    /// 保存したアカウント情報で、トークンを発行できない(サーバーが UNAUTHENTICATED を返した)ことを表す。
    /// </summary>
    /// <remarks>
    /// 新しいアカウントを勝手に作ると元のデータに戻れなくなるので、基盤は登録し直さず、保存した情報も消さない。
    /// アプリは、ユーザーが新しく始めると選んだときだけ ClearAsync する。
    /// </remarks>
    public sealed class UnusableAccountException : Exception
    {
        /// <summary>
        /// サーバーから返ったエラーを受け取って作る。
        /// </summary>
        /// <param name="innerException">IssueToken が返したエラー。</param>
        public UnusableAccountException(Exception innerException)
            : base("The server rejected the saved account.", innerException)
        {
        }
    }
}
